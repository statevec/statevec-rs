//! The exporter's default labels are the exporting crate's Cargo `name` and
//! `version`, expanded where the macro is called, not the SDK's.
#[allow(dead_code)]
#[path = "../examples/projector_latest/plugin.rs"]
mod plugin;
use plugin::Latest;
use statevec_projector_api::plugin::ffi::*;
statevec_projector_api::export_projector_plugin!(Latest);

fn label(view: SvBytes) -> &'static [u8] {
    // SAFETY: the generated table lends static bytes of exactly `len`.
    unsafe { std::slice::from_raw_parts(view.ptr, view.len as usize) }
}

#[test]
fn the_exporter_declares_this_crates_name_and_version_by_default() {
    let mut discovery = SvDiscovery { table: std::ptr::null(), table_bytes: 0 };
    // SAFETY: a writable local discovery output of exactly the size passed.
    assert_eq!(unsafe { statevec_projector_entry(std::mem::size_of::<SvDiscovery>() as u64, &mut discovery) }, 0);
    assert_eq!(discovery.table_bytes, std::mem::size_of::<SvProjectorLogged>() as u64);
    // SAFETY: the generated table is a static logged table of that size.
    let logged = unsafe { *discovery.table.cast::<SvProjectorLogged>() };
    let described = logged.described;
    assert_ne!(described.base.h.provided_caps & PROJECTOR_METADATA_CAPABILITY, 0);
    assert_ne!(described.base.h.required_caps & PROJECTOR_LOG_CAPABILITY, 0);
    assert!(logged.install_log.is_some());
    assert_eq!(env!("CARGO_PKG_NAME"), "statevec-projector-examples", "this crate, not the SDK's");
    assert_eq!(label(described.name), env!("CARGO_PKG_NAME").as_bytes());
    assert_eq!(label(described.revision), env!("CARGO_PKG_VERSION").as_bytes());
}
