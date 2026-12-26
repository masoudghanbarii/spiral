//! `spiral-app --self-check`: what the installer and the release build ask
//! before they trust a bundle.

#[test]
fn this_build_passes_its_own_self_check() {
    assert_eq!(spiral_app::self_check(), Ok(()));
}
