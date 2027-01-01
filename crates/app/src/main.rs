#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

//! Kestrel application entry point.

use std::borrow::Cow;
use std::sync::Arc;

use gpui_kit::component::TitleBar;
use gpui_kit::{
    AppContext as _, Bounds, QuitMode, TaskExt as _, WindowBounds, WindowOptions, point, px, size,
};
use kestrel_ai::OpenAiAssistant;
use kestrel_core::{
    AiAssistant, InMemoryProfileStore, JsonProfileStore, KeyringSecretStore, ProfileService,
    ProfileStore, ProviderFactory, ProviderRegistry, SecretStore,
};
use kestrel_ssh::{KnownHostsStore, TunnelManager, TunneledFactory};
use kestrel_terminal::{PtyBackend, SystemExternalLauncher, TerminalBackend};
use kestrel_ui::icons::KestrelIcons;
use kestrel_ui::panels::k8s_terminal_panel::TerminalServices;
use kestrel_ui::runtime::TokioRuntime;
use kestrel_ui::session::{LoadOutcome, SessionStore, SharedSessionStore, resolve_window_bounds};
use kestrel_ui::state::AppServices;
use kestrel_ui::update::UpdateServices;
use kestrel_ui::workspace_view::WorkspaceView;
use tracing_subscriber::EnvFilter;

mod demo;
mod icon_assets;
#[cfg(target_os = "macos")]
mod mac_menu;
#[cfg(windows)]
mod win_icon;

fn init_tracing() {
    let filter = EnvFilter::from_default_env()
        .add_directive(
            "tokio_postgres=info"
                .parse()
                .expect("valid tracing directive"),
        )
        .add_directive(
            "tokio_postgres::simple_query=info"
                .parse()
                .expect("valid tracing directive"),
        )
        .add_directive("russh=info".parse().expect("valid tracing directive"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

/// Asset source that serves Kestrel's extra icons on top of the component bundle.
struct CompositeAssets;

impl gpui_kit::AssetSource for CompositeAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = icon_assets::load(path) {
            return Ok(Some(bytes));
        }
        if let Some(bytes) = KestrelIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<gpui_kit::SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(KestrelIcons.list(path)?);
        paths.extend(
            icon_assets::PATHS
                .iter()
                .copied()
                .filter(|name| name.starts_with(path))
                .map(Into::into),
        );
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

fn main() {
    init_tracing();

    let demo = std::env::args().skip(1).any(|arg| arg == "--demo")
        || std::env::var("KESTREL_DEMO").ok().as_deref() == Some("1");
    let official_build = option_env!("KESTREL_OFFICIAL_BUILD") == Some("1");
    let current_exe = std::env::current_exe().ok();
    let restart_args: Vec<String> = std::env::args().skip(1).collect();
    let cache_dir = directories::ProjectDirs::from("dev", "kestrel", "kestrel")
        .map(|project_dirs| project_dirs.cache_dir().to_path_buf())
        .unwrap_or_else(|| std::env::temp_dir().join("kestrel-updates"));

    if official_build
        && !demo
        && let Some(exe) = current_exe.clone()
    {
        let cache_dir = cache_dir.clone();
        let _ = std::thread::Builder::new()
            .name("kestrel-update-cleanup".to_string())
            .spawn(move || {
                kestrel_updater::cleanup_stale_files(&exe, Some(cache_dir.as_path()));
            });
    }

    let runtime = match TokioRuntime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!(error = %err, "could not start the I/O runtime");
            eprintln!("Kestrel could not start its I/O runtime: {err}");
            return;
        }
    };

    let (store, startup_warning): (Arc<dyn ProfileStore>, Option<String>) = if demo {
        let store = InMemoryProfileStore::new();
        for profile in demo::profiles() {
            if let Err(err) = store.upsert(profile) {
                tracing::warn!(error = %err, "could not seed a demo connection");
            }
        }
        (Arc::new(store), None)
    } else {
        match JsonProfileStore::open_default() {
            Ok(store) => (Arc::new(store), None),
            Err(err) => {
                let warning = format!(
                    "The profile store could not be opened ({err}). Connections are kept in \
                     memory and will not survive a restart."
                );
                tracing::warn!(error = %err, "falling back to an in-memory profile store");
                (Arc::new(InMemoryProfileStore::default()), Some(warning))
            }
        }
    };

    let secrets: Arc<dyn SecretStore> = Arc::new(KeyringSecretStore::default());
    let profiles = Arc::new(ProfileService::new(store, secrets.clone()));
    let known_hosts = Arc::new(match KnownHostsStore::default_managed_path() {
        Ok(path) => KnownHostsStore::new(path),
        Err(err) => {
            tracing::error!(
                error = %err,
                "could not resolve the configuration directory; SSH host keys are disabled"
            );
            KnownHostsStore::fail_closed()
        }
    });
    let tunnels = Arc::new(TunnelManager::new(known_hosts.clone()));
    let providers = ProviderRegistry::new();
    let tunneled = |factory: Arc<dyn ProviderFactory>| -> Arc<dyn ProviderFactory> {
        Arc::new(TunneledFactory::new(factory, tunnels.clone()))
    };
    providers.register(tunneled(Arc::new(
        kestrel_provider_postgres::PostgresProviderFactory,
    )));
    providers.register(tunneled(Arc::new(
        kestrel_provider_mssql::MssqlProviderFactory,
    )));
    providers.register(tunneled(Arc::new(
        kestrel_provider_mysql::MySqlProviderFactory,
    )));
    // ClickHouse does not support SSH tunnels yet, so it is registered directly.
    providers.register(Arc::new(
        kestrel_provider_clickhouse::ClickHouseProviderFactory,
    ));
    providers.register(Arc::new(kestrel_provider_kubernetes::KubeProviderFactory));
    providers.register(tunneled(Arc::new(
        kestrel_provider_redis::RedisProviderFactory,
    )));
    providers.register(Arc::new(kestrel_provider_rabbitmq::RabbitMqProviderFactory));
    providers.register(Arc::new(kestrel_provider_minio::MinioProviderFactory));
    providers.register(Arc::new(kestrel_provider_jenkins::JenkinsProviderFactory));
    providers.register(Arc::new(kestrel_provider_mongodb::MongoDbFactory));
    providers.register(Arc::new(
        kestrel_provider_elasticsearch::ElasticsearchFactory,
    ));
    if demo {
        // Registered last so the in-process factories replace the real ones for the demo run.
        providers.register(Arc::new(demo::DemoPostgresFactory::default()));
        providers.register(Arc::new(demo::DemoClickHouseFactory));
        providers.register(Arc::new(demo::DemoKubeFactory));
        providers.register(Arc::new(demo::DemoRedisFactory));
        providers.register(Arc::new(demo::DemoRabbitMqFactory));
        providers.register(Arc::new(demo::DemoMinioFactory));
        providers.register(Arc::new(demo::DemoJenkinsFactory));
        providers.register(Arc::new(demo::DemoMongoDbFactory));
    }
    let ai: Arc<dyn AiAssistant> = if demo {
        Arc::new(demo::DemoAiAssistant::new())
    } else {
        Arc::new(OpenAiAssistant::open_default(secrets.clone()))
    };
    let services = AppServices {
        profiles,
        secrets,
        providers: Arc::new(providers),
        ai,
        startup_warning,
        ssh_host_keys: known_hosts,
    };

    gpui_kit::application()
        .with_assets(CompositeAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let sweep_handle = runtime.handle();
            cx.set_global(runtime);
            drop(sweep_handle.spawn_blocking(|| {
                match kestrel_terminal::session_dir::sweep_stale_sessions() {
                    Ok(removed) if removed > 0 => {
                        tracing::info!(removed, "swept stale terminal session directories");
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(
                            error = %error,
                            "could not sweep stale terminal session directories"
                        );
                    }
                }
            }));
            drop(sweep_handle);
            cx.set_global(services);
            let terminal_backend: Arc<dyn TerminalBackend> = if demo {
                Arc::new(demo::DemoTerminalBackend::new())
            } else {
                Arc::new(PtyBackend::new())
            };
            cx.set_global(TerminalServices {
                backend: terminal_backend,
                launcher: Arc::new(SystemExternalLauncher::new()),
            });
            if official_build
                && !demo
                && let Some(exe) = current_exe.clone()
            {
                match kestrel_updater::GithubUpdater::new(
                    env!("CARGO_PKG_VERSION"),
                    exe,
                    cache_dir.clone(),
                ) {
                    Ok(updater) => {
                        cx.set_global(UpdateServices {
                            service: Arc::new(updater),
                            restart_args: restart_args.clone(),
                        });
                    }
                    Err(error) => {
                        tracing::warn!(error = %error, "could not initialize the self-updater");
                    }
                }
            }
            let min_window_size = size(px(900.), px(600.));
            let mut window_bounds = WindowBounds::Windowed(Bounds::new(
                point(px(80.), px(80.)),
                size(px(1180.), px(780.)),
            ));
            if !demo && let Some(path) = SessionStore::default_path() {
                let store = Arc::new(SessionStore::new(path));
                if let LoadOutcome::Loaded(session) = store.load()
                    && let Some(saved_window) = session.window
                {
                    let mut displays = Vec::new();
                    let primary_id = cx.primary_display().map(|display| {
                        let id = display.id();
                        displays.push(display.visible_bounds());
                        id
                    });
                    for display in cx.displays() {
                        if primary_id != Some(display.id()) {
                            displays.push(display.visible_bounds());
                        }
                    }
                    window_bounds = resolve_window_bounds(saved_window, &displays, min_window_size);
                }
                cx.set_global(SharedSessionStore(store));
            }
            kestrel_ui::init(cx);
            #[cfg(target_os = "macos")]
            mac_menu::init(cx);
            // Kestrel has one window and restores its session on the next start, so closing the
            // window quits on macOS too instead of leaving an app without a window behind.
            cx.set_quit_mode(QuitMode::LastWindowClosed);

            let mut options = WindowOptions {
                window_bounds: Some(window_bounds),
                window_min_size: Some(min_window_size),
                ..TitleBar::window_options()
            };
            if let Some(titlebar) = options.titlebar.as_mut() {
                titlebar.title = Some("Kestrel".into());
            }

            let window = cx.open_window(options, move |window, cx| {
                window.set_window_title("Kestrel");
                let workspace = cx.new(|cx| WorkspaceView::new(window, cx));
                if demo {
                    let demo_view = std::env::var("KESTREL_DEMO_VIEW")
                        .unwrap_or_default()
                        .trim()
                        .to_ascii_lowercase();
                    workspace.update(cx, |workspace, cx| match demo_view.as_str() {
                        "logs" => {
                            workspace.open_demo_connection("score", demo::DEMO_QUERY, window, cx);
                            workspace.open_demo_logs_with_focus(
                                "prod-cluster",
                                "payments",
                                "api-7d9f8c-x2k9p",
                                true,
                                window,
                                cx,
                            );
                        }
                        "redis" => workspace.open_demo_panel("cache-prod", window, cx),
                        "rabbitmq" => workspace.open_demo_panel("mq-dev", window, cx),
                        "minio" => workspace.open_demo_panel("storage-dev", window, cx),
                        "jenkins" => workspace.open_demo_panel("ci-dev", window, cx),
                        "terminal" => {
                            workspace.open_demo_terminal(
                                "prod-cluster",
                                Some("payments"),
                                window,
                                cx,
                            );
                        }
                        "mongodb" => workspace.open_demo_mongo_collection(
                            "catalog-dev",
                            "shop",
                            "orders",
                            window,
                            cx,
                        ),
                        "clickhouse" => {
                            workspace.open_demo_connection(
                                "analytics-dev",
                                demo::DEMO_CLICKHOUSE_QUERY,
                                window,
                                cx,
                            );
                        }
                        _ => {
                            workspace.open_demo_connection("score", demo::DEMO_QUERY, window, cx);
                            workspace.open_demo_logs_with_focus(
                                "prod-cluster",
                                "payments",
                                "api-7d9f8c-x2k9p",
                                false,
                                window,
                                cx,
                            );
                        }
                    });
                }
                // Shut every embedded terminal session down cleanly before the I/O runtime goes.
                let workspace_for_quit = workspace.downgrade();
                cx.on_app_quit(move |cx| {
                    let _ = workspace_for_quit.update(cx, |workspace, cx| {
                        workspace.shutdown_terminals(cx);
                    });
                    async {}
                })
                .detach();
                cx.new(|cx| gpui_kit::component::Root::new(workspace, window, cx))
            });

            // The native window exists now, so hand Windows the embedded mark for both the
            // caption and the taskbar. This stays a runtime call: a build script or an `.rc`
            // manifest would collide with GPUI's own embedded Windows manifest.
            #[cfg(windows)]
            win_icon::apply_to_current_thread_windows();

            // Registered after the workspace so the workspace's quit observer runs first and
            // every live connection is disconnected while the I/O runtime still exists.
            cx.on_app_quit(|cx| {
                if cx.has_global::<TokioRuntime>() {
                    cx.remove_global::<TokioRuntime>().shutdown();
                }
                async {}
            })
            .detach();

            window.detach_and_log_err(cx);
        });
}
