// Training data for an NNUE net: self-play games at a fixed node count.
// The launcher starts one worker process per core (the search uses global
// state) and restarts a worker that crashes. Each worker appends finished
// games to its own chunk files, so stopping at any moment loses at most the
// game in progress, and a restart carries on from the saved positions.
#include "datagen.hpp"
#include "engine.hpp"
#include <algorithm>
#include <atomic>
#include <chrono>
#include <cstdio>
#include <ctime>
#include <fcntl.h>
#include <fstream>
#include <iomanip>
#include <io.h>
#include <iostream>
#include <mutex>
#include <process.h>
#include <random>
#include <share.h>
#include <sstream>
#include <sys/stat.h>
#include <thread>
#define NOMINMAX
#define WIN32_LEAN_AND_MEAN
#include <windows.h>

namespace petir_datagen {
namespace {
namespace fs=std::filesystem;
using namespace petir_header;

// One saved position, 32 bytes, little endian.
struct Record {
    std::uint64_t occupancy;    // bit n = square n, a1 = 0, h8 = 63
    std::uint8_t pieces[16];    // one nibble per occupied square in square order, low nibble first:
                                // type 0..5 = P N B R Q K, plus 8 for a black piece
    std::int16_t score;         // search score from White's side, centipawns
    std::uint8_t result;        // 0 Black won, 1 draw, 2 White won
    std::uint8_t sideToMove;    // 0 White, 1 Black
    std::uint8_t castleRights;  // 1 K, 2 Q, 4 k, 8 q
    std::uint8_t enPassantFile; // 0..7, 255 none
    std::uint8_t fiftyMoveCounter;
    std::uint8_t fullMoveNumber;
};
static_assert(sizeof(Record)==32);

// Worker exit codes the launcher acts on; anything else counts as a crash.
constexpr int exitDone=0,exitPaused=10,exitDiskLow=11,exitLocked=12,exitBadArguments=13;

// Game rules for the data.
constexpr int openingLimit=400;    // reject an opening when the first search is further off than this
constexpr int firstSavedPly=16;    // skip the random plies and the first searched moves
constexpr int winScore=1500,winPlies=8;
constexpr int drawStartPly=80,drawScore=10,drawPlies=16;
constexpr int maxGamePlies=400;

struct Settings {
    fs::path dir;
    int workers=11,worker=0,hashMb=16;
    std::int64_t nodes=25000,target=3000000000,minFreeGb=50,count=20;
    std::int64_t chunkPositions=1000000; // positions per finished chunk file
    bool check=false;
    fs::path file;
};
Settings parseSettings(int argc,char** argv) {
    Settings settings;
    for(int index=2;index<argc;++index) {
        const std::string key=argv[index];
        if(key=="--check") {settings.check=true;continue;}
        if(index+1>=argc)throw std::invalid_argument(key+" needs a value");
        const std::string value=argv[++index];
        if(key=="--dir")settings.dir=value;
        else if(key=="--file")settings.file=value;
        else if(key=="--workers")settings.workers=std::clamp(std::stoi(value),1,64);
        else if(key=="--worker")settings.worker=std::stoi(value);
        else if(key=="--hash")settings.hashMb=std::clamp(std::stoi(value),1,1024);
        else if(key=="--nodes")settings.nodes=std::max<std::int64_t>(1,std::stoll(value));
        else if(key=="--target")settings.target=std::max<std::int64_t>(1,std::stoll(value));
        else if(key=="--min-free-gb")settings.minFreeGb=std::max<std::int64_t>(0,std::stoll(value));
        else if(key=="--count")settings.count=std::max<std::int64_t>(0,std::stoll(value));
        else if(key=="--chunk")settings.chunkPositions=std::max<std::int64_t>(1,std::stoll(value));
        else throw std::invalid_argument("Unknown option "+key);
    }
    return settings;
}

std::string withCommas(std::int64_t value) {
    auto text=std::to_string(value);
    for(int index=static_cast<int>(text.size())-3;index>(value<0?1:0);index-=3)text.insert(static_cast<std::size_t>(index),",");
    return text;
}
std::string localTime(std::time_t time,const char* format) {
    std::tm parts{};localtime_s(&parts,&time);
    char text[64];std::strftime(text,sizeof(text),format,&parts);return text;
}
std::string workerName(int worker) {char text[8];std::snprintf(text,sizeof(text),"w%02d",worker);return text;}
std::string chunkName(int worker,int chunk,const char* extension) {
    char text[32];std::snprintf(text,sizeof(text),"%s_c%06d.%s",workerName(worker).c_str(),chunk,extension);return text;
}
// Parses "wNN_cNNNNNN.bin" or ".part"; false for any other file.
bool parseChunkName(const std::string& name,int& worker,int& chunk,bool& isPart) {
    if(name.size()<13 || name[0]!='w' || name.compare(3,2,"_c")!=0)return false;
    isPart=name.size()==16 && name.compare(11,5,".part")==0;
    if(!isPart && !(name.size()==15 && name.compare(11,4,".bin")==0))return false;
    for(int index:{1,2,5,6,7,8,9,10})if(name[static_cast<std::size_t>(index)]<'0' || name[static_cast<std::size_t>(index)]>'9')return false;
    worker=std::stoi(name.substr(1,2));chunk=std::stoi(name.substr(5,6));return true;
}

bool plausibleRecord(const Record& record) {
    const int pieceCount=std::popcount(record.occupancy);
    if(pieceCount<2 || pieceCount>32 || record.result>2 || record.sideToMove>1 || record.castleRights>15)return false;
    if(record.enPassantFile>7 && record.enPassantFile!=255)return false;
    int kings[2]={};
    for(int index=0;index<pieceCount;++index) {
        const int code=(record.pieces[index/2]>>(4*(index%2)))&15;
        if((code&7)>5)return false;
        if((code&7)==5)++kings[code>>3];
    }
    return kings[0]==1 && kings[1]==1;
}
Record makeRecord(const petir::Position& position,int sideToMove,int ply,int whiteScore) {
    Record record{};int pieceIndex=0;
    for(int square=0;square<64;++square) {
        const int piece=position.board[square];
        if(!piece)continue;
        record.occupancy|=std::uint64_t(1)<<square;
        const int code=(std::abs(piece)-1)|(piece<0?8:0);
        record.pieces[pieceIndex/2]|=static_cast<std::uint8_t>(code<<(4*(pieceIndex%2)));
        ++pieceIndex;
    }
    record.score=static_cast<std::int16_t>(std::clamp(whiteScore,-32000,32000));
    record.sideToMove=sideToMove==1?0:1;
    record.castleRights=position.castleRights&15;
    record.enPassantFile=position.enPassantFile==noEnPassant?255:position.enPassantFile;
    record.fiftyMoveCounter=position.fiftyMoveCounter;
    record.fullMoveNumber=static_cast<std::uint8_t>(std::min(ply/2+1,255));
    return record;
}
std::string recordFen(const Record& record) {
    char board[64]={};int pieceIndex=0;
    for(int square=0;square<64;++square) {
        if(!(record.occupancy>>square&1))continue;
        const int code=(record.pieces[pieceIndex/2]>>(4*(pieceIndex%2)))&15;++pieceIndex;
        const char letter="PNBRQK"[code&7];
        board[square]=code&8?static_cast<char>(letter-'A'+'a'):letter;
    }
    std::string fen;
    for(int rank=7;rank>=0;--rank) {
        int emptyCount=0;
        for(int file=0;file<8;++file) {
            const char piece=board[rank*8+file];
            if(!piece) {++emptyCount;continue;}
            if(emptyCount) {fen+=char('0'+emptyCount);emptyCount=0;}
            fen+=piece;
        }
        if(emptyCount)fen+=char('0'+emptyCount);
        if(rank)fen+='/';
    }
    fen+=record.sideToMove?" b ":" w ";
    std::string castling;
    for(int right=0;right<4;++right)if(record.castleRights&(1<<right))castling+="KQkq"[right];
    fen+=castling.empty()?"-":castling;
    fen+=' ';
    if(record.enPassantFile==255)fen+='-';
    else {fen+=char('a'+record.enPassantFile);fen+=record.sideToMove?'3':'6';}
    return fen+" "+std::to_string(record.fiftyMoveCounter)+" "+std::to_string(std::max<int>(1,record.fullMoveNumber));
}

// Cut a chunk left by a sudden stop back to whole, plausible records.
void trimChunk(const fs::path& path) {
    auto size=fs::file_size(path);
    size-=size%sizeof(Record);
    if(size) {
        std::ifstream input(path,std::ios::binary);Record record{};
        while(size) {
            input.seekg(static_cast<std::streamoff>(size-sizeof(Record)));
            if(!input.read(reinterpret_cast<char*>(&record),sizeof(record)) || plausibleRecord(record))break;
            size-=sizeof(Record);
        }
    }
    if(size!=fs::file_size(path))fs::resize_file(path,size);
}

struct Progress {
    std::int64_t total=0,bytes=0;
    std::vector<std::int64_t> perWorker;
};
Progress scanProgress(const fs::path& dir,int workers) {
    Progress progress;progress.perWorker.assign(static_cast<std::size_t>(workers)+1,0);
    std::error_code error;
    for(const auto& entry:fs::directory_iterator(dir,error)) {
        int worker=0,chunk=0;bool isPart=false;
        if(!parseChunkName(entry.path().filename().string(),worker,chunk,isPart))continue;
        // Ask the file itself: the directory listing lags for files still open for writing.
        const auto size=static_cast<std::int64_t>(fs::file_size(entry.path(),error));
        if(error)continue;
        progress.total+=size/32;progress.bytes+=size;
        if(worker>=0 && worker<=workers)progress.perWorker[static_cast<std::size_t>(worker)]+=size/32;
    }
    return progress;
}
std::int64_t freeGb(const fs::path& dir) {
    std::error_code error;const auto space=fs::space(dir,error);
    return error?-1:static_cast<std::int64_t>(space.available>>30);
}
// Held open without sharing for the life of the process: a second copy of the
// same worker (or launcher) cannot open it and exits.
bool takeLock(const fs::path& path) {
    int handle=-1;
    return _sopen_s(&handle,path.string().c_str(),_O_CREAT|_O_RDWR,_SH_DENYRW,_S_IREAD|_S_IWRITE)==0;
}
bool pauseRequested(const fs::path& dir) {std::error_code error;return fs::exists(dir/"pause.flag",error);}

// A click in the console window (QuickEdit) blocks the launcher's next print
// until Esc, which also stops status.txt; switch QuickEdit off.
void disableQuickEdit() {
    const HANDLE input=GetStdHandle(STD_INPUT_HANDLE);
    DWORD mode=0;
    if(input!=INVALID_HANDLE_VALUE && GetConsoleMode(input,&mode))
        SetConsoleMode(input,(mode&~DWORD(ENABLE_QUICK_EDIT_MODE))|ENABLE_EXTENDED_FLAGS);
}

class Worker {
    Settings settings;
    std::mt19937_64 random;
    std::FILE* file=nullptr;
    fs::path partPath;
    int chunk=0;
    std::int64_t partPositions=0;
    std::vector<Record> records;

    // An en passant square changes repetition identity only when capture is legal.
    static std::uint64_t repetitionKey(petir::Position position,int sideToMove) {
        if(position.enPassantFile!=noEnPassant) {
            bool canCaptureEnPassant=false;
            for(int move:petir::legalMoves(position,sideToMove))
                if(((move>>7)&127)==enPassantTarget) {canCaptureEnPassant=true;break;}
            if(!canCaptureEnPassant)position.enPassantFile=noEnPassant;
        }
        return petir_hashing_header::computeHashKey(position,sideToMove);
    }
    static bool inCheck(petir::Position position,int sideToMove) {
        return sideToMove==1?petir_tools::whiteInCheck(position):petir_tools::blackInCheck(position);
    }
    // Captures and promotions: the score after them belongs to the move, not the position.
    static bool isQuietMove(const petir::Position& position,int sideToMove,int move) {
        auto child=position;petir::makeMove(child,sideToMove,move);
        const int pawn=sideToMove==1?whitePawn:blackPawn;
        int pieces=0,childPieces=0,pawns=0,childPawns=0;
        for(int square=0;square<64;++square) {
            pieces+=position.board[square]!=0;childPieces+=child.board[square]!=0;
            pawns+=position.board[square]==pawn;childPawns+=child.board[square]==pawn;
        }
        return childPieces==pieces && childPawns==pawns;
    }
    int searchMove(const petir::Position& position,int sideToMove,const std::vector<int>& legal,int& score) {
        petir::prepareSearch(sideToMove,false,INT32_MAX);
        petir::searchLimits.nodes=settings.nodes;
        petir::searchTime.start(petir::TimeBudget{},petir::TimeManager::nowMs());
        int bestMove=0;
        try {(void)petir_uiterative::iterativeDeepening(49,sideToMove,maxNode,position);bestMove=rootBestMove;}
        catch(const std::exception&) {bestMove=petir_uiterative::completedMove;}
        if(std::find(legal.begin(),legal.end(),bestMove)==legal.end())bestMove=petir_uiterative::completedMove;
        if(std::find(legal.begin(),legal.end(),bestMove)==legal.end())bestMove=legal.front();
        score=petir_uiterative::completedDepth>0?petir_uiterative::completedScore:petir_ueval::evaluate(position,sideToMove,-20500,20500);
        return bestMove;
    }
    // Plays one game into records; false when the opening was rejected.
    bool playGame() {
        records.clear();
        petir::newGame();
        auto position=gamePosition;int sideToMove=1,ply=0;
        std::vector<std::pair<std::uint64_t,int>> earlier;
        const auto play=[&](int move,std::uint64_t key) {
            earlier.emplace_back(key,sideToMove);
            petir::makeMove(position,sideToMove,move);
            sideToMove=3-sideToMove;++ply;gamePlyCount=ply;
            petir_repetition::addRepetition(position.hashKey,sideToMove-1);
        };
        const int randomPlies=8+static_cast<int>(random()%2);
        while(ply<randomPlies) {
            const auto legal=petir::legalMoves(position,sideToMove);
            if(legal.empty())return false;
            play(legal[random()%legal.size()],repetitionKey(position,sideToMove));
        }
        int result=1,winStreak=0,drawStreak=0;
        for(;;) {
            const auto legal=petir::legalMoves(position,sideToMove);
            const bool checked=inCheck(position,sideToMove);
            if(legal.empty()) {result=checked?(sideToMove==1?0:2):1;break;}
            const auto key=repetitionKey(position,sideToMove);
            const auto repeats=std::count(earlier.begin(),earlier.end(),std::make_pair(key,sideToMove));
            if(repeats>=2 || petir::insufficientMaterial(position) || position.fiftyMoveCounter>=100 || ply>=maxGamePlies) {result=1;break;}
            int score=0;const int move=searchMove(position,sideToMove,legal,score);
            const int whiteScore=sideToMove==1?score:-score;
            if(ply==randomPlies && std::abs(whiteScore)>openingLimit)return false;
            const bool mateScore=std::abs(score)>=kingValue-100;
            if(ply>=firstSavedPly && !checked && !mateScore && isQuietMove(position,sideToMove,move))
                records.push_back(makeRecord(position,sideToMove,ply,whiteScore));
            winStreak=whiteScore>=winScore?std::max(winStreak,0)+1:whiteScore<=-winScore?std::min(winStreak,0)-1:0;
            if(std::abs(winStreak)>=winPlies) {result=winStreak>0?2:0;break;}
            drawStreak=ply>=drawStartPly && std::abs(score)<=drawScore?drawStreak+1:0;
            if(drawStreak>=drawPlies) {result=1;break;}
            play(move,key);
        }
        for(auto& record:records)record.result=static_cast<std::uint8_t>(result);
        return true;
    }
    void openPart() {
        partPath=settings.dir/chunkName(settings.worker,chunk,"part");
        file=std::fopen(partPath.string().c_str(),"ab");
        if(!file)throw std::runtime_error("Cannot open "+partPath.string());
        partPositions=static_cast<std::int64_t>(fs::file_size(partPath)/sizeof(Record));
    }
    void closePart(bool finished) {
        if(!file)return;
        std::fclose(file);file=nullptr;
        if(finished && partPositions>0)fs::rename(partPath,settings.dir/chunkName(settings.worker,chunk,"bin"));
    }
    void writeGame() {
        if(records.empty())return;
        if(std::fwrite(records.data(),sizeof(Record),records.size(),file)!=records.size() || std::fflush(file)!=0)
            throw std::runtime_error("Write failed: "+partPath.string());
        partPositions+=static_cast<std::int64_t>(records.size());
        if(partPositions>=settings.chunkPositions) {closePart(true);++chunk;openPart();}
    }
public:
    explicit Worker(Settings value):settings(std::move(value)) {}
    int run() {
        if(settings.dir.empty() || settings.worker<1 || settings.worker>settings.workers)return exitBadArguments;
        fs::create_directories(settings.dir);
        if(!takeLock(settings.dir/(workerName(settings.worker)+".lock")))return exitLocked;
        // Pick up this worker's files: finish every part but the newest, and
        // continue appending to that one.
        std::vector<std::pair<int,fs::path>> parts;int nextChunk=0;
        for(const auto& entry:fs::directory_iterator(settings.dir)) {
            int worker=0,number=0;bool isPart=false;
            if(!parseChunkName(entry.path().filename().string(),worker,number,isPart) || worker!=settings.worker)continue;
            nextChunk=std::max(nextChunk,number+1);
            if(isPart)parts.emplace_back(number,entry.path());
        }
        std::sort(parts.begin(),parts.end());
        for(auto& [number,path]:parts) {
            trimChunk(path);
            if(number!=parts.back().first)fs::rename(path,settings.dir/chunkName(settings.worker,number,"bin"));
        }
        chunk=parts.empty()?nextChunk:parts.back().first;
        const auto share=(settings.target+settings.workers-1)/settings.workers;
        auto saved=scanProgress(settings.dir,settings.workers).perWorker[static_cast<std::size_t>(settings.worker)];
        if(saved>=share) {
            if(!parts.empty())fs::rename(parts.back().second,settings.dir/chunkName(settings.worker,chunk,"bin"));
            return exitDone;
        }
        int entries=1;
        while(std::int64_t(entries)*2*static_cast<std::int64_t>(sizeof(petir_hashing_header::thashrecord))<=std::int64_t(settings.hashMb)*1048576)entries*=2;
        petir_hashing_header::hashTable.resize(static_cast<std::size_t>(entries));
        hashTableSize=entries;
        std::random_device device;
        random.seed((std::uint64_t(device())<<32)^device()^(std::uint64_t(settings.worker)<<48)^static_cast<std::uint64_t>(petir::TimeManager::nowMs()));
        openPart();
        for(std::int64_t games=0;saved<share;++games) {
            if(pauseRequested(settings.dir)) {closePart(false);return exitPaused;}
            if(games%50==0 && settings.minFreeGb>0) {
                const auto available=freeGb(settings.dir);
                if(available>=0 && available<settings.minFreeGb) {closePart(false);return exitDiskLow;}
            }
            if(!playGame())continue;
            writeGame();saved+=static_cast<std::int64_t>(records.size());
        }
        closePart(true);
        return exitDone;
    }
};

class Launcher {
    Settings settings;
    fs::path executable;
    std::mutex logMutex;
    std::atomic_int running=0,crashes=0,pausedWorkers=0,diskLowWorkers=0;

    void log(const std::string& text) {
        std::lock_guard lock(logMutex);
        const auto line=localTime(std::time(nullptr),"%Y-%m-%d %H:%M:%S")+"  "+text;
        std::cout<<line<<std::endl;
        std::ofstream(settings.dir/"datagen.log",std::ios::app)<<line<<'\n';
    }
    static std::string quoted(const std::string& text) {return text.find(' ')==std::string::npos?text:"\""+text+"\"";}
    void runWorker(int worker) {
        std::vector<std::string> arguments={quoted(executable.string()),"--datagen-worker","--dir",quoted(settings.dir.string()),
            "--workers",std::to_string(settings.workers),"--worker",std::to_string(worker),"--nodes",std::to_string(settings.nodes),
            "--target",std::to_string(settings.target),"--chunk",std::to_string(settings.chunkPositions),"--hash",std::to_string(settings.hashMb),"--min-free-gb",std::to_string(settings.minFreeGb)};
        std::vector<const char*> pointers;
        for(const auto& argument:arguments)pointers.push_back(argument.c_str());
        pointers.push_back(nullptr);
        std::vector<std::int64_t> recentCrashMs;
        for(;;) {
            const auto code=_spawnv(_P_WAIT,executable.string().c_str(),pointers.data());
            if(code==exitDone)break;
            if(code==exitPaused) {++pausedWorkers;break;}
            if(code==exitDiskLow) {++diskLowWorkers;log(workerName(worker)+" stopped: less than "+std::to_string(settings.minFreeGb)+" GB free");break;}
            if(code==exitLocked) {log(workerName(worker)+" is already running in another process");break;}
            if(code==exitBadArguments) {log(workerName(worker)+" rejected its arguments");break;}
            ++crashes;log(workerName(worker)+" ended with code "+std::to_string(code)+"; restarting in 30 s");
            const auto nowMs=petir::TimeManager::nowMs();
            recentCrashMs.push_back(nowMs);
            std::erase_if(recentCrashMs,[&](std::int64_t when) {return nowMs-when>600000;});
            if(recentCrashMs.size()>=5) {log(workerName(worker)+" crashed 5 times in 10 minutes; not restarting it");break;}
            std::this_thread::sleep_for(std::chrono::seconds(30));
            if(pauseRequested(settings.dir)) {++pausedWorkers;break;}
        }
        --running;
    }
    void writeStatus(const std::string& state,const std::vector<std::pair<std::int64_t,std::int64_t>>& samples) {
        const auto progress=scanProgress(settings.dir,settings.workers);
        std::ostringstream text;
        text<<"Petir data generation, updated "<<localTime(std::time(nullptr),"%Y-%m-%d %H:%M")<<'\n';
        text<<"state: "<<state<<'\n';
        text<<"positions: "<<withCommas(progress.total)<<" of "<<withCommas(settings.target)<<" ("
            <<std::fixed<<std::setprecision(2)<<100.0*double(progress.total)/double(settings.target)<<"%)\n";
        // Speed over the last hour of samples, or since the start before that.
        if(samples.size()>=2) {
            const auto& last=samples.back();
            auto first=samples.front();
            for(const auto& sample:samples)if(last.first-sample.first<=3600000) {first=sample;break;}
            const auto elapsedMs=last.first-first.first;
            if(elapsedMs>0 && last.second>first.second) {
                const double perHour=double(last.second-first.second)*3600000.0/double(elapsedMs);
                text<<"speed: "<<withCommas(static_cast<std::int64_t>(perHour))<<" positions per hour\n";
                if(progress.total<settings.target && running>0) {
                    const double hoursLeft=double(settings.target-progress.total)/perHour;
                    const auto finish=std::time(nullptr)+static_cast<std::time_t>(hoursLeft*3600);
                    text<<"expected finish: "<<localTime(finish,"%Y-%m-%d %H:%M")<<" (in "<<std::setprecision(1)<<hoursLeft/24<<" days)\n";
                }
            }
        }
        text<<"settings: "<<settings.workers<<" workers, "<<withCommas(settings.nodes)<<" nodes per move, hash "<<settings.hashMb<<" MB\n";
        text<<"data: "<<settings.dir.string()<<", "<<std::setprecision(2)<<double(progress.bytes)/1e9<<" GB; free on drive "<<freeGb(settings.dir)<<" GB\n";
        text<<"worker restarts after a crash: "<<crashes<<'\n';
        std::ofstream(settings.dir/"status.txt",std::ios::trunc)<<text.str();
    }
public:
    Launcher(Settings value,fs::path exe):settings(std::move(value)),executable(std::move(exe)) {}
    int run() {
        if(settings.dir.empty())return exitBadArguments;
        disableQuickEdit();
        fs::create_directories(settings.dir);
        if(!takeLock(settings.dir/"launcher.lock")) {std::cout<<"Data generation is already running for "<<settings.dir.string()<<std::endl;return exitLocked;}
        log("start: "+std::to_string(settings.workers)+" workers, "+withCommas(settings.nodes)+" nodes per move, target "+withCommas(settings.target));
        std::vector<std::pair<std::int64_t,std::int64_t>> samples;
        samples.emplace_back(petir::TimeManager::nowMs(),scanProgress(settings.dir,settings.workers).total);
        running=settings.workers;
        std::vector<std::thread> threads;
        for(int worker=1;worker<=settings.workers;++worker)threads.emplace_back([this,worker] {runWorker(worker);});
        writeStatus("running",samples);
        for(int seconds=0;running>0;++seconds) {
            std::this_thread::sleep_for(std::chrono::seconds(1));
            if(seconds%300!=299)continue;
            samples.emplace_back(petir::TimeManager::nowMs(),scanProgress(settings.dir,settings.workers).total);
            while(samples.size()>2 && samples.back().first-samples[1].first>3600000)samples.erase(samples.begin());
            writeStatus(pauseRequested(settings.dir)?"pausing (workers finish their current game)":"running",samples);
            std::cout<<"  "<<withCommas(samples.back().second)<<" positions"<<std::endl;
        }
        for(auto& thread:threads)thread.join();
        samples.emplace_back(petir::TimeManager::nowMs(),scanProgress(settings.dir,settings.workers).total);
        const std::string state=pausedWorkers>0?"paused (start.bat continues)":diskLowWorkers>0?"stopped: drive nearly full":
            scanProgress(settings.dir,settings.workers).total>=settings.target?"finished":"stopped (see datagen.log)";
        writeStatus(state,samples);
        log("launcher "+state);
        return 0;
    }
};

// Prints records as "FEN | White score | White result", or with --check only a summary.
int dump(const Settings& settings) {
    std::ifstream input(settings.file,std::ios::binary);
    if(!input)throw std::runtime_error("Cannot open "+settings.file.string());
    Record record{};
    std::int64_t count=0,implausible=0,illegal=0,checked=0,results[3]={},scoreByResult[3]={},blackToMove=0,absoluteScore=0;
    while(input.read(reinterpret_cast<char*>(&record),sizeof(record))) {
        ++count;
        if(!plausibleRecord(record)) {++implausible;continue;}
        const auto fen=recordFen(record);
        int sideToMove=1;
        try {
            auto position=petir::fromFen(fen,sideToMove);
            if(sideToMove==1?petir_tools::blackInCheck(position):petir_tools::whiteInCheck(position))++illegal;
            if(sideToMove==1?petir_tools::whiteInCheck(position):petir_tools::blackInCheck(position))++checked;
        } catch(const std::exception&) {++illegal;}
        ++results[record.result];scoreByResult[record.result]+=record.score;blackToMove+=record.sideToMove;absoluteScore+=std::abs(record.score);
        if(!settings.check && count<=settings.count)
            std::cout<<fen<<" | "<<record.score<<" | "<<(record.result==2?"1.0":record.result==1?"0.5":"0.0")<<'\n';
    }
    if(settings.check) {
        const auto valid=std::max<std::int64_t>(1,count-implausible);
        std::cout<<"records "<<count<<", implausible "<<implausible<<", illegal "<<illegal<<", side to move in check "<<checked<<'\n'
            <<"results White/draw/Black "<<results[2]<<" / "<<results[1]<<" / "<<results[0]
            <<", Black to move "<<blackToMove<<", mean |score| "<<absoluteScore/valid<<'\n'
            <<"mean White score when White won / drew / lost "<<scoreByResult[2]/std::max<std::int64_t>(1,results[2])
            <<" / "<<scoreByResult[1]/std::max<std::int64_t>(1,results[1])<<" / "<<scoreByResult[0]/std::max<std::int64_t>(1,results[0])<<'\n';
    }
    return implausible||illegal||checked?1:0;
}
}

bool isDatagenCommand(int argc,char** argv) {
    if(argc<2)return false;
    const std::string command=argv[1];
    return command=="--datagen" || command=="--datagen-worker" || command=="--datagen-dump";
}
int run(int argc,char** argv) {
    const std::string command=argv[1];
    auto settings=parseSettings(argc,argv);
    if(command=="--datagen-worker")return Worker(settings).run();
    if(command=="--datagen-dump")return dump(settings);
    auto executable=fs::absolute(argv[0]);
    if(!executable.has_extension())executable+=".exe";
    return Launcher(settings,executable).run();
}
}
