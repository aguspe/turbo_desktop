// Prevents a console window from appearing on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bridge;
mod config;
mod connection;
mod control;
mod deep_link;
mod fs_bridge;
mod menu;
mod navigation;
mod process_manager;
mod security;
mod server;
mod shell_bridge;
mod sudo_bridge;
mod tray;
mod updater_bridge;
mod window;

/// A temporary directory belonging to this test run alone.
///
/// The tests used to share fixed names under the system's temporary directory,
/// so two runs at once — two checkouts, or two apps scaffolded from this shell —
/// created, wrote and removed each other's files and failed at random.
#[cfg(test)]
pub(crate) fn test_temp_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("turbo-desktop-tests-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create this test run's temporary directory");
    dir
}

use config::PathConfigurationStore;
use connection::{ConnectionMonitor, Transition, VisitError};
use std::sync::Arc;
use std::time::Duration;
use tauri::webview::PageLoadEvent;
use tauri::{Listener, Manager, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_deep_link::DeepLinkExt;

/// How often to check that the app server is still answering.
const PROBE_INTERVAL: Duration = Duration::from_secs(5);

/// Import the Dev Inspector where the page asks for it, and hand it to the
/// bridge to start.
const LOAD_THE_INSPECTOR: &str = r#"(function () {
  var bridge = window.__TURBO_DESKTOP__;
  if (!bridge || !bridge._inspectorUrl) return;

  var url = bridge._inspectorUrl();
  if (!url) return;

  import(url).then(bridge._startInspector).catch(bridge._inspectorFailed);
})()"#;

fn main() {
    env_logger::init();

    let builder = tauri::Builder::default();

    // A link followed, or a file opened, while the app is running starts the
    // app a second time on Windows and Linux. That copy hands over what it
    // was started with and leaves; this is the one that receives it. Links
    // go on to the deep link handler; files are taken from the arguments.
    // Registered before anything else, so the second copy gets no further.
    #[cfg(not(target_os = "macos"))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, cwd| {
        let files = deep_link::paths_from_launch(args.into_iter(), std::path::Path::new(&cwd));
        if files.is_empty() {
            deep_link::bring_forward(app);
        } else {
            deep_link::handle_files(app, files);
        }
    }));

    builder
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    use tauri::Manager;
                    use tauri_plugin_global_shortcut::ShortcutState;

                    if event.state() != ShortcutState::Pressed {
                        return;
                    }
                    let registered = app.state::<bridge::RegisteredShortcuts>();
                    if let Some((id, accelerator)) = registered.named(shortcut.id()) {
                        bridge::shortcut_pressed(app, &id, &accelerator);
                    }
                })
                .build(),
        )
        .manage(bridge::RegisteredShortcuts::default())
        .manage(bridge::BridgeMenuItems::default())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(process_manager::ProcessManager::new())
        .manage(server::ServerAddress::default())
        .manage(window::LastWindowSize::default())
        .manage(window::FocusTracker::default())
        .manage(security::UserGrants::default())
        .manage(deep_link::PendingOpenedFiles::default())
        .manage(deep_link::PendingLink::default())
        .manage(deep_link::RecentlyOpened::default())
        // Files dragged from the Finder/Explorer onto any window reach the web
        // layer as bridge events, with their paths granted for the session.
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::DragDrop(drag) = event {
                bridge::handle_drag_drop(window.app_handle(), drag);
            }
        })
        // Inject turbo-desktop.js into every page load across all webviews.
        .on_page_load(|webview, payload| {
            if let PageLoadEvent::Finished = payload.event() {
                // Already there in a window this shell built, which runs it
                // before the page. Does nothing the second time.
                let js = include_str!("../../src/turbo-desktop.js");
                let _ = webview.eval(js);

                // The inspector is a module, and a script run before the
                // page cannot import one. This one, run after it, can.
                let _ = webview.eval(LOAD_THE_INSPECTOR);

                log::info!("Injected turbo-desktop.js into {}", payload.url());
            }
        })
        .setup(move |app| {
            quit_when_asked_to_stop(app.handle().clone());

            // Under `tauri dev` the bundled pages come from a development
            // server rather than from the bundle. Its address is ours too.
            if let Some(dev_url) = app.config().build.dev_url.as_ref() {
                security::trust_development_origin(dev_url);
            }

            // Loaded here rather than in main() because a packaged app reads it
            // from the bundle's resource directory, which needs the app handle.
            let loaded = window::ConfigLookup::for_app(app)
                .load()
                .map_err(Box::<dyn std::error::Error>::from)?;

            match &loaded.source {
                Some(path) => log::info!("Configuration loaded from {}", path.display()),
                None => log::warn!(
                    "No {} found — starting with development defaults",
                    window::CONFIG_FILENAME
                ),
            }

            let app_config = loaded.config;
            let server_url = app_config.server_url.clone();
            let app_name = app_config.app_name.clone();
            let user_agent = app_config.user_agent.clone();
            let window_config = app_config.window.clone();
            let path_config_url = window::path_config_url(&app_config);
            let shell_defaults = app_config.clone();

            // Remembered window size, if the user has one. This file is theirs to
            // edit, so it can only carry geometry — never anything from the
            // security policy, which comes from the config above.
            let preferences = window::load_preferences(app.path().app_config_dir().ok().as_deref());
            let (window_width, window_height) = preferences.window_size(&window_config);
            log::debug!("Opening window at {}x{}", window_width, window_height);

            // Shared as an Arc so the background fetch task can hold on to it.
            let config_store = Arc::new(PathConfigurationStore::new());
            let config_store_for_fetch = config_store.clone();

            // Start with rules rather than none: the copy the server gave us last
            // time, or the one shipped in the bundle. The fetch below replaces
            // them when it succeeds.
            let cache_dir = app.path().app_config_dir().ok();
            let resource_dir = app.path().resource_dir().ok();
            match config::startup_configuration(cache_dir.as_deref(), resource_dir.as_deref()) {
                Some((path_config, source)) => {
                    log::info!(
                        "Path configuration: {} rules from the {:?}",
                        path_config.rules.len(),
                        source
                    );
                    config_store.set(path_config);
                }
                None => log::info!("No path configuration yet; asking the server"),
            }
            app.manage(config_store);
            app.manage(app_config);

            let app_handle = app.handle().clone();

            // Build and set the native menu bar
            let menu = menu::build_menu(&app_handle)?;
            app.set_menu(menu)?;

            // Handle menu events
            let menu_handle = app_handle.clone();
            app.on_menu_event(move |_app, event| {
                menu::handle_menu_event(&menu_handle, event.id().as_ref());
            });

            // Build the main window here rather than in tauri.conf.json, so it can
            // carry the runtime configuration: the user agent the Rails gem detects
            // on, and the window geometry from turbo-desktop.config.json. Opening
            // straight at the app URL also avoids loading a local page and then
            // scripting a redirect away from it.
            let url: url::Url = server_url.parse().expect("Invalid server URL");

            // Start the app server before deciding what to show, so a configured
            // app opens on its own rather than waiting for someone to run the
            // server by hand. The waiting page and the connection monitor take it
            // from here: the window moves to the app as soon as it answers.
            // Ask whose server is there, not merely whether something answers:
            // a different Rails app on the same port would otherwise be adopted
            // silently, and the window would open on someone else's project.
            let liveness = tauri::async_runtime::block_on(connection::server_liveness(
                &url,
                &path_config_url,
                &user_agent,
            ));
            let config_dir = loaded.source.as_deref().and_then(|p| p.parent());
            let decision = server::decide(&shell_defaults.server, liveness);

            match &decision {
                server::Decision::Start => {
                    let handle = app.handle().clone();
                    let server_config = shell_defaults.server.clone();
                    let dir = config_dir.map(|d| d.to_path_buf());

                    // Opened before the server starts, so the handshake can carry
                    // it. Without this the app's own Ruby cannot reach a single
                    // native capability.
                    let control = tauri::async_runtime::block_on(control::start(handle.clone()))
                        .map_err(|e| log::warn!("{}", e))
                        .ok();
                    if let Some(channel) = &control {
                        app.manage(channel.clone());
                    }

                    if let Err(e) = tauri::async_runtime::block_on(server::start(
                        &handle,
                        &server_config,
                        dir.as_deref(),
                        control.as_ref(),
                    )) {
                        log::warn!("{}", e);
                    }
                }
                server::Decision::AlreadyRunning => {
                    log::info!("A server is already answering; leaving it alone")
                }
                server::Decision::PortHeldByAnotherApp => {
                    log::warn!(
                        "Something is listening at {} but it does not answer as this app. \
                         Not starting the app server: the port is already taken. \
                         Stop whatever is using it, or set a different server_url in {}.",
                        url,
                        window::CONFIG_FILENAME
                    );
                }
                server::Decision::NotConfigured => {}
            }

            // From here on, "up" means what the decision above meant by it: an
            // app that owns its server waits for its own, a hosted app for any.
            let probe = connection::Probe::for_app(
                &shell_defaults.server,
                path_config_url.clone(),
                user_agent.clone(),
            );
            app.manage(probe.clone());

            let reachable_at_startup = server::opens_app_at_startup(&decision, liveness);
            let target = if reachable_at_startup {
                WebviewUrl::External(url.clone())
            } else {
                let error = match decision {
                    server::Decision::PortHeldByAnotherApp => VisitError::PortInUse,
                    _ => VisitError::NetworkFailure,
                };
                log::info!("Waiting for {}", url);
                WebviewUrl::App(format!("error.html?error={}", error.slug()).into())
            };

            // A bundled server picks its own port, so the window opens on the
            // waiting page and moves across when the handshake arrives. Nothing
            // polls: the server says when it is ready.
            let waiting = app.handle().clone();
            let listening_on = app.handle().clone();
            listening_on.listen("turbo-desktop://server-ready", move |event| {
                let payload = event.payload().trim_matches('"').to_string();
                if payload.is_empty() {
                    return;
                }
                if let Ok(target) = payload.parse::<url::Url>() {
                    if let Some(window) = waiting.get_webview_window("main") {
                        log::info!("The app server is up; moving the window to {}", target);
                        if let Err(e) = window.navigate(target) {
                            log::warn!("Could not move the window to the app: {}", e);
                        }
                    }
                }
            });

            let main_window = window::apply_shell_defaults(
                WebviewWindowBuilder::new(app, "main", target),
                &app.handle().clone(),
                &shell_defaults,
                "main",
            )
            .title(&app_name)
            .inner_size(window_width, window_height)
            .min_inner_size(window_config.min_width, window_config.min_height)
            .resizable(window_config.resizable)
            .build()?;

            // Track the size as it changes. A handler registered on the builder
            // does not apply to windows created here, so it is attached directly.
            // This is a fallback for exits that reach us after the window is gone;
            // normally the size is read from the window itself on the way out.
            let size_handle = app.handle().clone();
            let focus_config = shell_defaults.navigation.clone();
            main_window.on_window_event(move |event| match event {
                tauri::WindowEvent::Resized(size) => {
                    if let Some(window) = size_handle.get_webview_window("main") {
                        if let Ok(scale) = window.scale_factor() {
                            size_handle.state::<window::LastWindowSize>().set(
                                f64::from(size.width) / scale,
                                f64::from(size.height) / scale,
                            );
                        }
                    }
                }
                tauri::WindowEvent::Focused(focused) => {
                    on_focus_changed(&size_handle, &focus_config, *focused);
                }
                _ => {}
            });

            // Fetch path configuration from the server in the background
            let rules = PathConfigurationSource {
                url: path_config_url.clone(),
                user_agent: user_agent.clone(),
                store: config_store_for_fetch.clone(),
                cache_dir: cache_dir.clone(),
            };
            let at_startup = rules.clone();
            tauri::async_runtime::spawn(async move { at_startup.refresh().await });

            // Watch the server so a drop is noticed while the app sits idle.
            // The web layer cannot see this on its own: the browser's `offline`
            // event reports the machine losing its network, not the app server
            // going away, which is the case that actually happens.
            watch_connection(
                app_handle.clone(),
                url.clone(),
                probe,
                reachable_at_startup,
                rules,
            );

            // Links from outside the app: your-app://orders/123
            let deep_link_app = app_handle.clone();
            app.deep_link().on_open_url(move |event| {
                deep_link::handle(&deep_link_app, event.urls());
            });

            // The link that started the app, if one did. It arrived before
            // anything was listening.
            if let Ok(Some(urls)) = app.deep_link().get_current() {
                deep_link::handle(&app_handle, urls);
            }

            // Files from outside the app: a double-click on an associated
            // type. Windows and Linux pass them as launch arguments; macOS
            // raises RunEvent::Opened instead, handled in run() below.
            #[cfg(not(target_os = "macos"))]
            deep_link::handle_files(
                &app_handle,
                deep_link::paths_from_launch(
                    std::env::args(),
                    &std::env::current_dir().unwrap_or_default(),
                ),
            );

            // Set up the system tray icon
            if let Err(e) = tray::setup_tray(&app_handle) {
                log::warn!("Could not set up system tray: {}", e);
            }

            log::info!("Turbo Desktop started — server: {}", server_url);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            navigation::handle_visit_proposal,
            navigation::update_window_title,
            navigation::page_loaded,
            navigation::page_loading,
            navigation::close_modal,
            navigation::dismiss_modal,
            bridge::handle_bridge_message,
            bridge::send_bridge_response,
            connection::retry_connection,
            window::get_window_info,
        ])
        .build(tauri::generate_context!())
        .expect("Error building Turbo Desktop")
        .run(|app_handle, event| {
            // Both, because which one arrives depends on how the app was closed:
            // the last window closing raises ExitRequested, while the Quit menu
            // item terminates through Cocoa and only reaches Exit.
            if matches!(
                event,
                tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit
            ) {
                shut_down(app_handle);
            }

            // macOS delivers associated files as an event — at launch or into
            // the running app. Other platforms pass them as arguments instead:
            // to this process at setup, or to a second one that hands them on.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Opened { urls } = &event {
                let files: Vec<std::path::PathBuf> = urls
                    .iter()
                    .filter_map(|url| url.to_file_path().ok())
                    .collect();
                deep_link::handle_files(app_handle, files);
            }
        });
}

/// What has to happen before the process ends, however it ends.
pub(crate) fn shut_down(app: &tauri::AppHandle) {
    log::debug!("Shutting down; saving window size");
    remember_window_size(app);
    app.state::<process_manager::ProcessManager>()
        .kill_all_blocking();
}

/// Tell the page the window came back, and whether it is due a refresh.
///
/// The decision is made here because the threshold lives in the config, but it
/// is only a proposal: the page can refuse it, and does by default when someone
/// is typing.
fn on_focus_changed(
    app: &tauri::AppHandle,
    config: &window::NavigationConfig,
    focused: bool,
) {
    let tracker = app.state::<window::FocusTracker>();

    if !focused {
        tracker.left();
        return;
    }

    // No recorded absence means this is the window opening, not returning.
    let Some(away_seconds) = tracker.returned() else {
        return;
    };

    let refreshing = window::should_refresh_after(config, away_seconds);
    if refreshing {
        log::info!("Back after {}s — proposing a refresh", away_seconds);
    }

    if let Some(main) = app.get_webview_window("main") {
        window::deliver_to_page(
            &main,
            "focus",
            &serde_json::json!({ "awaySeconds": away_seconds, "refreshing": refreshing }),
        );
    }
}

/// Hand a URL to whatever the operating system uses for it.
pub fn open_externally(app: &tauri::AppHandle, url: &url::Url) {
    use tauri_plugin_opener::OpenerExt;

    log::info!("Opening {} outside the app", url);
    if let Err(e) = app.opener().open_url(url.as_str(), None::<&str>) {
        log::warn!("Could not open {}: {}", url, e);
    }
}

/// Quit properly when the process is told to stop.
///
/// Ctrl+C on `turbo-desktop dev`, a `kill`, or the terminal closing ends the
/// process where it stands, and the server it started is left running with
/// nothing to stop it. Quitting instead goes through the same exit as the
/// Quit menu, which stops what the app started.
#[cfg(unix)]
fn quit_when_asked_to_stop(app: tauri::AppHandle) {
    use tokio::signal::unix::{signal, SignalKind};

    tauri::async_runtime::spawn(async move {
        let (Ok(mut terminate), Ok(mut interrupt), Ok(mut hangup)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
            signal(SignalKind::hangup()),
        ) else {
            log::warn!("Could not listen for signals; a kill will not stop the app server");
            return;
        };

        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
            _ = hangup.recv() => {}
        }

        log::info!("Asked to stop; quitting");
        app.exit(0);
    });
}

#[cfg(not(unix))]
fn quit_when_asked_to_stop(_app: tauri::AppHandle) {}

/// Where the path configuration comes from and where it goes.
#[derive(Clone)]
struct PathConfigurationSource {
    url: String,
    user_agent: String,
    store: std::sync::Arc<config::PathConfigurationStore>,
    cache_dir: Option<std::path::PathBuf>,
}

impl PathConfigurationSource {
    async fn refresh(&self) {
        match config::refresh_from_server(
            &self.url,
            &self.user_agent,
            &self.store,
            self.cache_dir.as_deref(),
        )
        .await
        {
            Ok(rules) => log::info!("Path configuration: {} rules from the server", rules),
            Err(e) => {
                log::warn!("Could not fetch path configuration: {}", e);
                log::info!("Keeping the rules already loaded");
            }
        }
    }
}

/// Poll the app server and tell the web layer when reachability changes.
///
/// Only transitions are emitted, so a server that stays down is reported once
/// rather than every few seconds.
fn watch_connection(
    app: tauri::AppHandle,
    url: url::Url,
    probe: connection::Probe,
    reachable_at_startup: bool,
    rules: PathConfigurationSource,
) {
    tauri::async_runtime::spawn(async move {
        let mut monitor = ConnectionMonitor::new();

        // Seed the monitor so a start on the error page is already "offline" and
        // recovery gets announced rather than passing silently.
        if !reachable_at_startup {
            for _ in 0..2 {
                monitor.record(false);
            }
        }

        loop {
            tokio::time::sleep(PROBE_INTERVAL).await;

            // A bundled server chooses its own port, so what to probe is
            // whatever it announced. Falling back to the configured URL keeps a
            // developer's own `rails server` watched exactly as before.
            let watching = server::ServerAddress::announced(&app)
                .and_then(|address| address.parse::<url::Url>().ok())
                .unwrap_or_else(|| url.clone());

            let reachable = probe.server_is_up(&watching).await;

            let payload = match monitor.record(reachable) {
                Transition::WentOffline(error) => {
                    log::warn!("Lost the connection to {}", watching);
                    serde_json::json!({ "online": false, "error": error })
                }
                Transition::CameOnline => {
                    log::info!("Reconnected to {}", watching);
                    // Before going back to the app, so the first page it
                    // shows is already presented by the server's rules. An
                    // app that starts its own server always finds it down at
                    // launch, and this is the first time it can be asked.
                    rules.refresh().await;
                    return_to_app_if_on_error_page(&app, &watching);
                    serde_json::json!({ "online": true, "error": null })
                }
                Transition::Unchanged => continue,
            };

            window::deliver_to_all(&app, "connection", &payload);
        }
    });
}

/// Send the window back to the app once the server answers again.
///
/// Only when it is sitting on the bundled error page — if the app is still
/// loaded, navigating would throw away whatever the person was doing, and the
/// web layer handles that case itself with the connection event.
///
/// Recovery is driven from here rather than by the error page polling, because
/// that page runs under the bundle's content security policy and cannot reach
/// the server to find out for itself.
fn return_to_app_if_on_error_page(app: &tauri::AppHandle, url: &url::Url) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let Ok(current) = window.url() else {
        return;
    };

    if !security::is_bundled_app_origin(&current) {
        return;
    }

    log::info!("Returning to {}", url);
    if let Err(e) = window.navigate(url.clone()) {
        log::warn!("Could not navigate back to the app: {}", e);
    }
}

/// Write the last known window size so the next launch reopens at it.
///
/// Best-effort: failing to write preferences is not worth interrupting a quit,
/// so problems are logged and dropped. Called from every plausible exit point,
/// and writing the same size twice is harmless.
fn remember_window_size(app: &tauri::AppHandle) {
    // Measure the window if it is still there, otherwise use the last size we saw.
    // outer_size, not inner_size: the whole window is what the builder reproduces
    // on the next launch, so it is what has to be measured. The window manager may
    // also have shrunk the window to fit the screen's usable area, and recording
    // the result of that settles on a stable size instead of losing the title bar
    // height again on every launch.
    let current = app
        .get_webview_window("main")
        .and_then(|window| Some((window.outer_size().ok()?, window.scale_factor().ok()?)))
        .map(|(size, scale)| (f64::from(size.width) / scale, f64::from(size.height) / scale));

    let Some((width, height)) = current.or_else(|| app.state::<window::LastWindowSize>().get())
    else {
        log::debug!("No window size available; nothing to save");
        return;
    };
    let Ok(dir) = app.path().app_config_dir() else {
        log::warn!("No config directory available; window size not saved");
        return;
    };

    let preferences = window::Preferences {
        window: Some(window::WindowPreferences { width, height }),
    };

    if let Err(e) = window::save_preferences(&dir, &preferences) {
        log::warn!("Could not save window preferences: {}", e);
    }
}
