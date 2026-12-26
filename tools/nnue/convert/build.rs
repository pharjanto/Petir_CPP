// Builds the Syzygy probing library (third_party/fathom, C) into both tools.
fn main() {
    let fathom = "../../../third_party/fathom";
    println!("cargo:rerun-if-changed={fathom}");
    let mut build = cc::Build::new();
    build.file(format!("{fathom}/tbprobe.c")).include(fathom).warnings(false);
    build.flag_if_supported("/std:c11").flag_if_supported("/experimental:c11atomics");
    build.compile("fathom");
}
