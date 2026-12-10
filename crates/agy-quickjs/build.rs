use std::env;

fn main() {
    let sources = [
        "csrc/quickjs/dtoa.c",
        "csrc/quickjs/libregexp.c",
        "csrc/quickjs/libunicode.c",
        "csrc/quickjs/quickjs.c",
        "csrc/agy_qjs_bridge.c",
    ];
    let headers = [
        "csrc/quickjs/builtin-array-fromasync.h",
        "csrc/quickjs/builtin-iterator-zip-keyed.h",
        "csrc/quickjs/builtin-iterator-zip.h",
        "csrc/quickjs/cutils.h",
        "csrc/quickjs/dtoa.h",
        "csrc/quickjs/libregexp-opcode.h",
        "csrc/quickjs/libregexp.h",
        "csrc/quickjs/libunicode-table.h",
        "csrc/quickjs/libunicode.h",
        "csrc/quickjs/list.h",
        "csrc/quickjs/quickjs-atom.h",
        "csrc/quickjs/quickjs-c-atomics.h",
        "csrc/quickjs/quickjs-opcode.h",
        "csrc/quickjs/quickjs.h",
    ];

    for path in sources.iter().chain(headers.iter()) {
        println!("cargo:rerun-if-changed={path}");
    }

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    let profile = env::var("PROFILE").unwrap_or_default();
    let mut build = cc::Build::new();
    build
        .include("csrc/quickjs")
        .opt_level(if profile == "release" { 2 } else { 1 })
        .define("_GNU_SOURCE", None)
        .define("NDEBUG", None)
        .warnings(false)
        .extra_warnings(false)
        .flag_if_supported("-Wno-implicit-const-int-float-conversion");

    if target_os == "windows" {
        build.define("WIN32_LEAN_AND_MEAN", None);
        if build.get_compiler().is_like_msvc() {
            build.flag("/std:c11").flag("/experimental:c11atomics");
        } else {
            build.flag("-std=c11");
        }
    } else {
        build.flag_if_supported("-std=c11");
    }

    for src in &sources {
        build.file(src);
    }

    build.compile("agy_quickjs_c");
}
