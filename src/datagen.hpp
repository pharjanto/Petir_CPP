#pragma once

namespace petir_datagen {
// True when argv[1] is one of the --datagen commands.
bool isDatagenCommand(int argc,char** argv);
// Runs that command after petir::initialize; returns the process exit code.
int run(int argc,char** argv);
}
