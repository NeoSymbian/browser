// SPDX-License-Identifier: GPL-3.0-only
//! Compiles the screens with the neoui kit (`@neoui`) and its translations (O2) plus the app's own `po/` (none yet).
fn main() {
    neoui_kit::compile_po("ui/app.slint", &[], &["po".into()]);
}
