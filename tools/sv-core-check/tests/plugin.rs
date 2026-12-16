use statevec_api::plugin::*;
use statevec_api::{RuntimeCommandRef, TypedTxContext};
use statevec_model::{SchemaRegistry, Version};

struct Module;
struct Configured(SchemaRegistry);
struct Runtime;

impl CoreModule for Module {
    type Configured = Configured;
    fn configure(&self, _: CoreConfig<'_>) -> Result<Configured, ConfigureError> {
        Ok(Configured(SchemaRegistry::with_records(Version::new(1, 0), &[])))
    }
}
impl ConfiguredCore for Configured {
    type Runtime = Runtime;
    fn metadata(&self) -> CoreMetadata<'_> {
        CoreMetadata::new("checked", "v1", &self.0)
    }
    fn create_instance(&self) -> Result<Runtime, CoreCreateError> {
        Ok(Runtime)
    }
}
impl CoreRuntime for Runtime {
    const TX_INVARIANTS: Option<TxInvariantHook<Self>> = None;
    fn initialize_core(&self, _: &mut PluginTx<'_>, _: &[u8]) -> Result<(), CoreTxError> {
        Ok(())
    }
    fn migrate(&self, _: &mut MigrationTx<'_>, _: CoreVersion, _: &[u8]) -> Result<(), CoreTxError> {
        Ok(())
    }
    fn run_tx(&self, tx: &mut PluginTx<'_>, _: &RuntimeCommandRef<'_>) -> Result<(), CoreTxError> {
        let amount = business::quote(tx.ref_tx_time_ns()?);
        let counter = std::cell::Cell::new(amount);
        use std::sync::atomic::{AtomicU64, Ordering};
        let requests = AtomicU64::new(0);
        requests.fetch_add(1, Ordering::Relaxed);
        let balance = std::sync::Mutex::new(amount);
        *balance.lock().unwrap() = amount;
        let totals = std::sync::RwLock::new((amount,));
        #[cfg(feature = "debug-mutation")]
        {
            statevec_api::sv_debug!(tx, "{}", counter.replace(1));
            statevec_api::sv_debug!(tx, "{}", requests.fetch_add(1, Ordering::Relaxed));
            statevec_api::sv_debug!(tx, "{}", { *balance.lock().unwrap() += 1; amount });
            statevec_api::sv_debug!(tx, "{}", { totals.write().unwrap().0 = 0; amount });
        }
        statevec_api::sv_debug!(tx, "{}", requests.load(Ordering::Relaxed));
        statevec_api::sv_debug!(tx, "{}", *balance.lock().unwrap());
        statevec_api::sv_debug!(tx, "{}", totals.read().unwrap().0);
        statevec_api::sv_debug!(tx, "{}", counter.get());
        Ok(())
    }
}
statevec_api::export_core_plugin!(Module);
