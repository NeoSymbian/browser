// SPDX-License-Identifier: Apache-2.0
//! GL3: with `NEOMESA_DIR` naming a folder that holds fork/mesa's `libneomesa.a` and `libneodrm.a`
//! (`neosymbian/build.sh`'s `BUILDDIR/neosymbian`), the engine links Mesa in and can draw with OpenGL ES (`cfg(gles)`,
//! `src/gles.rs`); without it, SWGL only.

fn main() {
    println!("cargo::rustc-check-cfg=cfg(gles)");
    println!("cargo::rerun-if-env-changed=NEOMESA_DIR");
    let Some(dir) = std::env::var_os("NEOMESA_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    for lib in ["libneomesa.a", "libneodrm.a"] {
        let path = dir.join(lib);
        assert!(path.exists(), "NEOMESA_DIR: no {}", path.display());
        println!("cargo::rerun-if-changed={}", path.display());
    }
    println!("cargo::rustc-cfg=gles");
    // the TRAP harness Mesa's P.I.P.S. calls need (src/trap.cpp)
    println!("cargo::rerun-if-changed=src/trap.cpp");
    symbian_cc::build(true)
        .file("src/trap.cpp")
        .compile("neowebe_trap");
    println!("cargo::rustc-link-search=native={}", dir.display());
    // neodrm first: Mesa's renamed libc calls (neosymbian_open...) resolve into it
    println!("cargo::rustc-link-lib=static=neodrm");
    println!("cargo::rustc-link-lib=static=neomesa");
}
