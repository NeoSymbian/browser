// SPDX-License-Identifier: GPL-3.0-only
//! (O2) The app's po/ stays in step with its @tr strings and leaves the kit's to neoui.po.
#[test]
fn po_fits_the_ui() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    neoui_kit::po::check(&dir.join("po"), &[&dir.join("ui")]);
}
