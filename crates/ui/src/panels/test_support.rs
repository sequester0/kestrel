//! Shared scaffolding for the panel smoke tests.
//!
//! Each domain panel needs the same globals as the application (I/O runtime, profile service,
//! provider registry) before it can lease a session. Keeping that setup here avoids four copies
//! of the wiring in the panel test modules.

use std::sync::Arc;

use gpui_kit::App;
use kestrel_core::{
    InMemoryProfileStore, InMemorySecretStore, ProfileService, ProviderFactory, ProviderRegistry,
    SecretStore,
};

use crate::runtime::TokioRuntime;
use crate::state::AppServices;

/// Installs the global services used by a panel test with `factory` registered.
pub fn install_services(cx: &mut App, factory: Arc<dyn ProviderFactory>) {
    gpui_kit::init(cx);
    crate::init(cx);

    let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
    let profiles = Arc::new(ProfileService::new(
        Arc::new(InMemoryProfileStore::new()),
        secrets.clone(),
    ));
    let providers = ProviderRegistry::new();
    providers.register(factory);

    cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
    cx.set_global(AppServices {
        profiles,
        secrets,
        providers: Arc::new(providers),
        ai: Arc::new(crate::test_support::TestAiAssistant::new()),
        startup_warning: None,
    });
}
