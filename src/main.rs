#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod keyring_manager;
mod tunnel;

use config::{
    AppConfig, TunnelConfig, load_app_config, load_configs, save_app_config, save_configs,
};
use slint::{Model, ModelRc, SharedString, VecModel};
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use zeroize::Zeroizing;

slint::include_modules!();

fn s2r(s: SharedString) -> String {
    s.to_string()
}
fn r2s(s: &str) -> SharedString {
    SharedString::from(s)
}

fn has_saved_proxy_password(c: &TunnelConfig) -> bool {
    keyring_manager::get_password(
        &keyring_manager::get_proxy_service_name(&c.id),
        &c.proxy_username,
    )
    .map(|p| !p.is_empty())
    .unwrap_or(false)
}

fn config_to_data(
    c: &TunnelConfig,
    running_info: Option<&tunnel::TunnelTelemetry>,
    is_reconnecting: bool,
    has_saved_password: bool,
) -> TunnelData {
    let is_running = running_info.is_some();
    let (uptime_str, tx_rx_str, signal_val) = if let Some(tel) = running_info {
        let elapsed = tel.start_time.elapsed().as_secs();
        let hours = elapsed / 3600;
        let mins = (elapsed % 3600) / 60;
        let secs = elapsed % 60;
        let uptime = if hours > 0 {
            format!("{}h {}m {}s", hours, mins, secs)
        } else if mins > 0 {
            format!("{}m {}s", mins, secs)
        } else {
            format!("{}s", secs)
        };

        let tx = tel.tx_bytes.load(Ordering::Relaxed) as f64;
        let rx = tel.rx_bytes.load(Ordering::Relaxed) as f64;

        fn format_bytes(b: f64) -> String {
            if b >= 1_048_576.0 {
                format!("{:.1} MB", b / 1_048_576.0)
            } else if b >= 1024.0 {
                format!("{:.1} KB", b / 1024.0)
            } else {
                format!("{} B", b)
            }
        }

        let tx_rx = format!("{} / {}", format_bytes(rx), format_bytes(tx));
        let signal = if tx > 0.0 || rx > 0.0 { 4 } else { 3 };
        (r2s(&uptime), r2s(&tx_rx), signal)
    } else {
        (r2s("Not Connected"), r2s("0 B / 0 B"), 0)
    };

    TunnelData {
        id: r2s(&c.id),
        name: r2s(&c.name),
        local_port: r2s(&c.local_port.to_string()),
        proxy_host: r2s(&c.proxy_host),
        proxy_port: r2s(&c.proxy_port.to_string()),
        proxy_username: r2s(&c.proxy_username),
        save_proxy_password: c.save_proxy_password,
        has_saved_password,
        rsa_key_path: r2s(&c.rsa_key_path),
        target_host: r2s(&c.target_host),
        target_port: r2s(&c.target_port.to_string()),
        auto_connect: c.auto_connect,
        is_running,
        is_reconnecting,
        uptime: uptime_str,
        tx_rx: tx_rx_str,
        signal: signal_val,
    }
}

fn data_to_config(d: &TunnelData) -> TunnelConfig {
    TunnelConfig {
        id: s2r(d.id.clone()),
        name: s2r(d.name.clone()),
        local_port: s2r(d.local_port.clone()).parse().unwrap_or(8080),
        proxy_host: s2r(d.proxy_host.clone()),
        proxy_port: s2r(d.proxy_port.clone()).parse().unwrap_or(22),
        proxy_username: s2r(d.proxy_username.clone()),
        save_proxy_password: d.save_proxy_password,
        rsa_key_path: s2r(d.rsa_key_path.clone()),
        target_host: s2r(d.target_host.clone()),
        target_port: s2r(d.target_port.clone()).parse().unwrap_or(80),
        auto_connect: d.auto_connect,
    }
}

fn app_config_to_settings(c: &AppConfig) -> AppSettings {
    AppSettings {
        connection_timeout: r2s(&c.connection_timeout.to_string()),
        minimize_to_tray: c.minimize_to_tray,
        start_on_boot: c.start_on_boot,
    }
}

fn settings_to_app_config(s: &AppSettings) -> AppConfig {
    AppConfig {
        connection_timeout: s2r(s.connection_timeout.clone()).parse().unwrap_or(10),
        minimize_to_tray: s.minimize_to_tray,
        start_on_boot: s.start_on_boot,
    }
}

type TunnelState = (Arc<AtomicBool>, Arc<tunnel::TunnelTelemetry>);

struct AppState {
    configs: Vec<TunnelConfig>,
    running_tunnels: HashMap<String, TunnelState>,
    reconnecting_tunnels: std::collections::HashSet<String>,
    reconnect_delays: HashMap<String, u64>,
    reconnect_generations: HashMap<String, u64>,
    tunnel_logs: HashMap<String, Arc<tunnel::TunnelLogger>>,
}

fn get_or_create_logger(st: &mut AppState, id: &str) -> Arc<tunnel::TunnelLogger> {
    st.tunnel_logs
        .entry(id.to_string())
        .or_insert_with(|| Arc::new(tunnel::TunnelLogger::new()))
        .clone()
}

fn bump_reconnect_gen(st: &mut AppState, id: &str) -> u64 {
    let entry = st.reconnect_generations.entry(id.to_string()).or_insert(0);
    *entry = entry.wrapping_add(1);
    *entry
}

fn format_log_text(snapshot: &str) -> SharedString {
    if snapshot.is_empty() {
        r2s("No logs yet. Start the tunnel to capture the latest attempt.")
    } else {
        r2s(snapshot)
    }
}

fn main() {
    let app = AppWindow::new().unwrap_or_else(|e| {
        eprintln!("Fatal: Failed to create application window: {}", e);
        std::process::exit(1);
    });

    let app_config = load_app_config();
    update_auto_start(app_config.start_on_boot);

    let app_weak_close = app.as_weak();
    // Slint window hiding on close
    app.window().on_close_requested(move || {
        if let Some(app) = app_weak_close.upgrade()
            && app.get_settings().minimize_to_tray
        {
            return slint::CloseRequestResponse::HideWindow;
        }
        let _ = slint::quit_event_loop();
        slint::CloseRequestResponse::KeepWindowShown
    });

    let state = Arc::new(Mutex::new(AppState {
        configs: load_configs(),
        running_tunnels: HashMap::new(),
        reconnecting_tunnels: std::collections::HashSet::new(),
        reconnect_delays: HashMap::new(),
        reconnect_generations: HashMap::new(),
        tunnel_logs: HashMap::new(),
    }));
    let last_log_version = Rc::new(Cell::new(0u64));

    app.set_settings(app_config_to_settings(&app_config));

    let tunnels_model = Rc::new(VecModel::default());
    app.set_tunnels(ModelRc::from(tunnels_model.clone()));

    // Initial load
    {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        for c in &st.configs {
            tunnels_model.push(config_to_data(c, None, false, false));
        }
        let active = st.running_tunnels.len() as i32;
        let total = st.configs.len() as i32;
        app.set_active_tunnels_count(active);
        app.set_stopped_tunnels_count(total - active);
    }

    // Callbacks
    let state_clone = state.clone();
    let tunnels_model_clone = tunnels_model.clone();
    let app_weak = app.as_weak();
    app.on_update_search(move || {
        if let Some(app) = app_weak.upgrade() {
            let query = app.get_search_text().to_string().to_lowercase();
            let st = state_clone.lock().unwrap_or_else(|p| p.into_inner());
            let mut new_data = Vec::new();
            for c in &st.configs {
                if query.is_empty() || c.name.to_lowercase().contains(&query) {
                    let info = st.running_tunnels.get(&c.id).map(|(_, tel)| tel.as_ref());
                    let is_recon = st.reconnecting_tunnels.contains(&c.id);
                    new_data.push(config_to_data(c, info, is_recon, false));
                }
            }
            let active = st.running_tunnels.len() as i32;
            let total = st.configs.len() as i32;
            app.set_active_tunnels_count(active);
            app.set_stopped_tunnels_count(total - active);
            tunnels_model_clone.set_vec(new_data);
        }
    });

    let app_weak_tray = app.as_weak();
    app.on_minimize_to_tray_clicked(move || {
        if let Some(app) = app_weak_tray.upgrade() {
            let _ = app.window().hide();
        }
    });

    let state_clone = state.clone();
    let app_weak = app.as_weak();
    app.on_create_new(move || {
        let mut st = state_clone.lock().unwrap_or_else(|p| p.into_inner());
        let new_c = TunnelConfig::default();
        st.configs.push(new_c.clone());
        let _ = save_configs(&st.configs);
        drop(st);

        if let Some(app) = app_weak.upgrade() {
            app.set_search_text("".into());
            app.invoke_update_search();
            app.set_selected_id(r2s(&new_c.id));
            app.set_edit_data(config_to_data(&new_c, None, false, false));
        }
    });

    let state_clone = state.clone();
    let app_weak = app.as_weak();
    app.on_save_config(move |data: TunnelData| {
        let mut st = state_clone.lock().unwrap_or_else(|p| p.into_inner());
        let updated = data_to_config(&data);

        if !updated.save_proxy_password {
            let _ = keyring_manager::delete_password(
                &keyring_manager::get_proxy_service_name(&updated.id),
                &updated.proxy_username,
            );
        }

        if let Some(pos) = st.configs.iter().position(|c| c.id == updated.id) {
            let old_username = st.configs[pos].proxy_username.clone();
            if old_username != updated.proxy_username {
                let _ = keyring_manager::delete_password(
                    &keyring_manager::get_proxy_service_name(&updated.id),
                    &old_username,
                );
            }
            st.configs[pos] = updated.clone();
        }
        let _ = save_configs(&st.configs);
        drop(st);

        if let Some(app) = app_weak.upgrade() {
            app.set_selected_id("".into());
            app.invoke_update_search();
        }
    });

    let app_weak_browse = app.as_weak();
    app.on_browse_rsa_key(move || {
        let app_weak = app_weak_browse.clone();
        thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new().set_title("Select SSH Private Key");
            if let Some(home) = dirs::home_dir() {
                let ssh_dir = home.join(".ssh");
                if ssh_dir.exists() {
                    dialog = dialog.set_directory(&ssh_dir);
                }
            }
            if let Some(path) = dialog.pick_file() {
                let path_str = path.to_string_lossy().to_string();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = app_weak.upgrade() {
                        let mut data = app.get_edit_data();
                        data.rsa_key_path = r2s(&path_str);
                        app.set_edit_data(data);
                    }
                });
            }
        });
    });

    app.on_save_settings(move |settings: AppSettings| {
        let updated = settings_to_app_config(&settings);
        let _ = save_app_config(&updated);
        update_auto_start(updated.start_on_boot);
    });

    let state_clone = state.clone();
    let app_weak = app.as_weak();
    app.on_select_tunnel(move |id: SharedString| {
        if let Some(app) = app_weak.upgrade() {
            let st = state_clone.lock().unwrap_or_else(|p| p.into_inner());
            let id = s2r(id);
            if let Some(c) = st.configs.iter().find(|x| x.id == id) {
                app.set_selected_id(r2s(&id));
                let info = st.running_tunnels.get(&c.id).map(|(_, tel)| tel.as_ref());
                let is_recon = st.reconnecting_tunnels.contains(&c.id);
                app.set_edit_data(config_to_data(c, info, is_recon, has_saved_proxy_password(c)));
            }
        }
    });

    let state_clone = state.clone();
    let app_weak = app.as_weak();
    app.on_clear_saved_password(move |id: SharedString| {
        let id_str = s2r(id);
        let proxy_user = {
            let st = state_clone.lock().unwrap_or_else(|p| p.into_inner());
            st.configs
                .iter()
                .find(|x| x.id == id_str)
                .map(|c| c.proxy_username.clone())
        };
        if let Some(username) = proxy_user {
            let _ = keyring_manager::delete_password(
                &keyring_manager::get_proxy_service_name(&id_str),
                &username,
            );
        }
        if let Some(app) = app_weak.upgrade()
            && s2r(app.get_selected_id()) == id_str
        {
            let mut data = app.get_edit_data();
            data.has_saved_password = false;
            app.set_edit_data(data);
        }
    });

    let state_clone = state.clone();
    let app_weak = app.as_weak();
    app.on_toggle_auto_connect(move |id: SharedString, auto_connect: bool| {
        let mut st = state_clone.lock().unwrap_or_else(|p| p.into_inner());
        let id_str = s2r(id);
        if let Some(pos) = st.configs.iter().position(|x| x.id == id_str) {
            st.configs[pos].auto_connect = auto_connect;
            let _ = save_configs(&st.configs);
        }
        drop(st);
        if let Some(app) = app_weak.upgrade() {
            app.invoke_update_search();
        }
    });

    let state_clone = state.clone();
    let app_weak = app.as_weak();
    app.on_copy_tunnel(move |id: SharedString| {
        let mut st = state_clone.lock().unwrap_or_else(|p| p.into_inner());
        let id_str = s2r(id);
        if let Some(pos) = st.configs.iter().position(|x| x.id == id_str) {
            let mut new_c = st.configs[pos].clone();
            new_c.id = uuid::Uuid::new_v4().to_string();
            new_c.name = format!("{} (Copy)", new_c.name);
            st.configs.push(new_c);
            let _ = save_configs(&st.configs);
        }
        drop(st);
        if let Some(app) = app_weak.upgrade() {
            app.invoke_update_search();
        }
    });

    let state_clone = state.clone();
    let app_weak = app.as_weak();
    let last_log_ver_open = last_log_version.clone();
    app.on_open_logs(move |id: SharedString| {
        if let Some(app) = app_weak.upgrade() {
            let id_str = s2r(id);
            let (name, snapshot, version) = {
                let mut st = state_clone.lock().unwrap_or_else(|p| p.into_inner());
                let name = st
                    .configs
                    .iter()
                    .find(|x| x.id == id_str)
                    .map(|c| c.name.clone())
                    .unwrap_or_default();
                let logger = get_or_create_logger(&mut st, &id_str);
                (name, logger.snapshot(), logger.version())
            };
            last_log_ver_open.set(version);
            app.set_log_tunnel_id(r2s(&id_str));
            app.set_log_tunnel_name(r2s(&name));
            app.set_log_content(format_log_text(&snapshot));
            app.set_show_logs_prompt(true);
        }
    });

    let state_clone = state.clone();
    let app_weak = app.as_weak();
    let last_log_ver_clear = last_log_version.clone();
    app.on_clear_logs(move |id: SharedString| {
        let id_str = s2r(id);
        let version = {
            let st = state_clone.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(logger) = st.tunnel_logs.get(&id_str) {
                logger.clear();
                logger.version()
            } else {
                0
            }
        };
        if let Some(app) = app_weak.upgrade()
            && s2r(app.get_log_tunnel_id()) == id_str
        {
            last_log_ver_clear.set(version);
            app.set_log_content(format_log_text(""));
        }
    });

    let app_weak = app.as_weak();
    app.on_close_logs(move || {
        if let Some(app) = app_weak.upgrade() {
            app.set_show_logs_prompt(false);
            app.set_log_tunnel_id("".into());
        }
    });

    let state_clone = state.clone();
    let app_weak = app.as_weak();
    app.on_delete_tunnel(move |id: SharedString| {
        let id_str = s2r(id);
        let mut st = state_clone.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pos) = st.configs.iter().position(|x| x.id == id_str) {
            let c = &st.configs[pos];
            let _ = keyring_manager::delete_password(
                &keyring_manager::get_proxy_service_name(&id_str),
                &c.proxy_username,
            );
            st.configs.remove(pos);
            let _ = save_configs(&st.configs);

            // Signal stop without joining on the UI thread (tunnel task shuts down with bounded timeouts)
            if let Some((running, _)) = st.running_tunnels.remove(&id_str) {
                running.store(false, Ordering::Relaxed);
            }
            bump_reconnect_gen(&mut st, &id_str);
            st.reconnecting_tunnels.remove(&id_str);
            st.reconnect_delays.remove(&id_str);
            st.tunnel_logs.remove(&id_str);
        }
        drop(st);
        if let Some(app) = app_weak.upgrade() {
            if s2r(app.get_log_tunnel_id()) == id_str {
                app.set_show_logs_prompt(false);
                app.set_log_tunnel_id("".into());
            }
            app.invoke_update_search();
        }
    });

    let state_clone = state.clone();
    let app_weak = app.as_weak();
    app.on_start_tunnel(move |id: SharedString, is_reconnect: bool| {
        let id = s2r(id);

        let lookup = {
            let st = state_clone.lock().unwrap_or_else(|p| p.into_inner());
            st.configs.iter().find(|x| x.id == id).map(|c| {
                (
                    c.proxy_username.clone(),
                    !c.rsa_key_path.trim().is_empty(),
                    c.auto_connect,
                    st.running_tunnels.contains_key(&id),
                )
            })
        };

        let Some((proxy_user, has_rsa_key, auto_connect, already_running)) = lookup else {
            return;
        };

        // Ignore stale auto-reconnect attempts if already running or auto-connect was disabled
        if is_reconnect && (already_running || !auto_connect) {
            return;
        }

        // Read keyring outside the AppState mutex
        let proxy_pass = keyring_manager::get_password(
            &keyring_manager::get_proxy_service_name(&id),
            &proxy_user,
        )
        .unwrap_or_default();

        let needs_proxy = !has_rsa_key && proxy_pass.is_empty();

        if let Some(app) = app_weak.upgrade() {
            if needs_proxy {
                app.set_prompt_tunnel_id(r2s(&id));
                app.set_prompt_needs_proxy(needs_proxy);
                app.set_show_password_prompt(true);
            } else {
                app.invoke_submit_passwords(r2s(&id), r2s(&proxy_pass), is_reconnect);
            }
        }
    });

    let state_clone = state.clone();
    let app_weak = app.as_weak();
    app.on_submit_passwords(
        move |id: SharedString, p_pass: SharedString, is_reconnect: bool| {
            let id = s2r(id);
            let mut p_pass = s2r(p_pass);

            // Load app settings before acquiring the AppState lock
            let timeout = load_app_config().connection_timeout;

            let maybe_config = {
                let st = state_clone.lock().unwrap_or_else(|p| p.into_inner());
                st.configs.iter().find(|x| x.id == id).cloned()
            };

            let Some(c) = maybe_config else {
                return;
            };

            let entered_new_pass = !p_pass.is_empty();
            if p_pass.is_empty() {
                p_pass = keyring_manager::get_password(
                    &keyring_manager::get_proxy_service_name(&id),
                    &c.proxy_username,
                )
                .unwrap_or_default();
            }

            // Only persist the password after authentication succeeds so a
            // wrong password never gets stuck in the OS keyring.
            let pass_to_save = if entered_new_pass && c.save_proxy_password {
                Some((
                    keyring_manager::get_proxy_service_name(&id),
                    c.proxy_username.clone(),
                    Zeroizing::new(p_pass.clone()),
                ))
            } else {
                None
            };

            let is_running = Arc::new(AtomicBool::new(true));
            let telemetry = Arc::new(tunnel::TunnelTelemetry {
                start_time: std::time::Instant::now(),
                tx_bytes: std::sync::atomic::AtomicU64::new(0),
                rx_bytes: std::sync::atomic::AtomicU64::new(0),
            });

            let logger = {
                let mut st = state_clone.lock().unwrap_or_else(|p| p.into_inner());
                // Signal any previous active run for this ID to exit cleanly
                if let Some((old_running, _)) = st.running_tunnels.remove(&id) {
                    old_running.store(false, Ordering::Relaxed);
                }
                bump_reconnect_gen(&mut st, &id);
                st.running_tunnels
                    .insert(id.clone(), (is_running.clone(), telemetry.clone()));
                st.reconnecting_tunnels.remove(&id);

                let logger = get_or_create_logger(&mut st, &id);
                logger.clear();
                logger.info(if is_reconnect {
                    format!("Reconnecting tunnel '{}'...", c.name)
                } else {
                    format!("Starting tunnel '{}'...", c.name)
                });
                logger
            };

            let is_running_clone = is_running.clone();
            let telemetry_clone = telemetry.clone();
            let logger_clone = logger.clone();
            let p_pass_zero = Zeroizing::new(p_pass);

            let id_clone = id.clone();
            let app_w = app_weak.clone();
            let app_auth = app_weak.clone();
            let id_auth = id.clone();
            let state_w = state_clone.clone();
            thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let result = rt.block_on(tunnel::start_tunnel(
                    c,
                    p_pass_zero,
                    is_running_clone.clone(),
                    telemetry_clone,
                    logger_clone.clone(),
                    timeout,
                    move || {
                        if let Some((service, username, pass)) = pass_to_save {
                            let _ = keyring_manager::save_password(&service, &username, &pass);
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(app) = app_auth.upgrade()
                                    && s2r(app.get_selected_id()) == id_auth
                                {
                                    let mut data = app.get_edit_data();
                                    data.has_saved_password = true;
                                    app.set_edit_data(data);
                                }
                            });
                        }
                    },
                ));

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(app) = app_w.upgrade() {
                        // Only mutate state if this run is still the active entry for id
                        let (is_current_run, stopped_unexpectedly, mut auto, uptime_secs) = {
                            let mut st = state_w.lock().unwrap_or_else(|p| p.into_inner());
                            let is_current = st
                                .running_tunnels
                                .get(&id_clone)
                                .map(|(flag, _)| Arc::ptr_eq(flag, &is_running_clone))
                                .unwrap_or(false);

                            if !is_current {
                                (false, false, false, 0u64)
                            } else {
                                let stopped_unexpectedly =
                                    is_running_clone.load(Ordering::Relaxed);
                                is_running_clone.store(false, Ordering::Relaxed);
                                let uptime = st
                                    .running_tunnels
                                    .remove(&id_clone)
                                    .map(|(_, tel)| tel.start_time.elapsed().as_secs())
                                    .unwrap_or(0);
                                let auto = st
                                    .configs
                                    .iter()
                                    .find(|x| x.id == id_clone)
                                    .map(|c| c.auto_connect)
                                    .unwrap_or(false);
                                (true, stopped_unexpectedly, auto, uptime)
                            }
                        };

                        if !is_current_run {
                            return;
                        }

                        match result {
                            Err(tunnel::TunnelError::UnknownHostKey(fingerprint, b64_line)) => {
                                app.set_prompt_host_key_fingerprint(r2s(&fingerprint));
                                app.set_prompt_host_key_line(r2s(&b64_line));
                                app.set_prompt_host_key_tunnel_id(r2s(&id_clone));
                                app.set_prompt_host_key_is_reconnect(is_reconnect);
                                app.set_show_host_key_prompt(true);
                                auto = false; // Don't auto-reconnect if host key is unverified
                            }
                            Err(tunnel::TunnelError::AuthenticationFailed) => {
                                // Clear any invalid stored password so cancelling the
                                // retry prompt doesn't leave a broken password saved.
                                let proxy_user = {
                                    let st = state_w.lock().unwrap_or_else(|p| p.into_inner());
                                    st.configs
                                        .iter()
                                        .find(|x| x.id == id_clone)
                                        .filter(|x| x.rsa_key_path.trim().is_empty())
                                        .map(|x| x.proxy_username.clone())
                                };
                                if let Some(username) = proxy_user {
                                    let _ = keyring_manager::delete_password(
                                        &keyring_manager::get_proxy_service_name(&id_clone),
                                        &username,
                                    );
                                    if s2r(app.get_selected_id()) == id_clone {
                                        let mut data = app.get_edit_data();
                                        data.has_saved_password = false;
                                        app.set_edit_data(data);
                                    }
                                }
                                app.set_auth_retry_tunnel_id(r2s(&id_clone));
                                app.set_show_auth_retry_prompt(true);
                                auto = false;
                            }
                            Err(tunnel::TunnelError::Message(e)) => {
                                if !is_reconnect {
                                    app.set_error_message(r2s(&e));
                                    app.set_show_error_prompt(true);
                                }
                            }
                            Ok(_) => {}
                        }

                        if stopped_unexpectedly && auto {
                            let (delay, my_gen) = {
                                let mut st = state_w.lock().unwrap_or_else(|p| p.into_inner());
                                st.reconnecting_tunnels.insert(id_clone.clone());
                                // Reset backoff if the connection was stable (> 60s uptime)
                                if uptime_secs > 60 {
                                    st.reconnect_delays.remove(&id_clone);
                                }
                                let delay =
                                    st.reconnect_delays.get(&id_clone).copied().unwrap_or(5);
                                let next_delay = (delay * 2).min(60);
                                st.reconnect_delays.insert(id_clone.clone(), next_delay);
                                let my_gen = bump_reconnect_gen(&mut st, &id_clone);
                                (delay, my_gen)
                            };
                            logger_clone.info(format!("Reconnect scheduled in {}s", delay));

                            let app_reconnect = app.as_weak();
                            let state_reconnect = state_w.clone();
                            let id_reconnect = id_clone.clone();
                            thread::spawn(move || {
                                thread::sleep(std::time::Duration::from_secs(delay));
                                let _ = slint::invoke_from_event_loop(move || {
                                    let should_reconnect = {
                                        let st = state_reconnect
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner());
                                        st.reconnect_generations.get(&id_reconnect) == Some(&my_gen)
                                            && !st.running_tunnels.contains_key(&id_reconnect)
                                    };
                                    if should_reconnect && let Some(app) = app_reconnect.upgrade() {
                                        app.invoke_start_tunnel(r2s(&id_reconnect), true);
                                    }
                                });
                            });
                        } else {
                            let mut st = state_w.lock().unwrap_or_else(|p| p.into_inner());
                            bump_reconnect_gen(&mut st, &id_clone);
                            st.reconnecting_tunnels.remove(&id_clone);
                            st.reconnect_delays.remove(&id_clone);
                        }

                        app.invoke_update_search();
                    }
                });
            });

            if let Some(app) = app_weak.upgrade() {
                app.invoke_update_search();
            }
        },
    );

    let state_clone = state.clone();
    let app_weak = app.as_weak();
    app.on_stop_tunnel(move |id: SharedString| {
        let id = s2r(id);
        let mut st = state_clone.lock().unwrap_or_else(|p| p.into_inner());
        // Signal stop without joining on the UI thread (tunnel task shuts down with bounded timeouts)
        if let Some((running, _)) = st.running_tunnels.remove(&id) {
            running.store(false, Ordering::Relaxed);
        }
        if let Some(logger) = st.tunnel_logs.get(&id).cloned() {
            logger.info("Stopped by user");
        }
        bump_reconnect_gen(&mut st, &id);
        st.reconnecting_tunnels.remove(&id);
        st.reconnect_delays.remove(&id);
        drop(st);
        if let Some(app) = app_weak.upgrade() {
            app.invoke_update_search();
        }
    });

    let app_weak_tofu = app.as_weak();
    app.on_accept_host_key(
        move |id: SharedString, b64_line: SharedString, is_reconnect: bool| {
            let b64 = s2r(b64_line);
            let id_str = s2r(id);

            if let Some(home) = dirs::home_dir() {
                let ssh_dir = home.join(".ssh");
                let _ = std::fs::create_dir_all(&ssh_dir);
                let kh_path = ssh_dir.join("known_hosts");
                use std::io::Write;
                if let Ok(mut file) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(kh_path)
                {
                    let _ = writeln!(file, "{}", b64);
                }
            }

            if let Some(app) = app_weak_tofu.upgrade() {
                app.set_show_host_key_prompt(false);
                app.invoke_start_tunnel(r2s(&id_str), is_reconnect);
            }
        },
    );

    let app_weak_tofu_rej = app.as_weak();
    app.on_reject_host_key(move || {
        if let Some(app) = app_weak_tofu_rej.upgrade() {
            app.set_show_host_key_prompt(false);
        }
    });

    // Telemetry timer update (also lazily refreshes the logs modal when open)
    let app_weak_timer = app.as_weak();
    let state_clone_timer = state.clone();
    let tunnels_model_timer = tunnels_model.clone();
    let last_log_ver_timer = last_log_version.clone();
    let _telemetry_timer = slint::Timer::default();
    _telemetry_timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(1000),
        move || {
            if let Some(app) = app_weak_timer.upgrade() {
                let st = state_clone_timer.lock().unwrap_or_else(|p| p.into_inner());
                let query = app.get_search_text().to_string().to_lowercase();

                let active = st.running_tunnels.len() as i32;
                let total = st.configs.len() as i32;
                app.set_active_tunnels_count(active);
                app.set_stopped_tunnels_count(total - active);

                let mut i = 0;
                for c in &st.configs {
                    if query.is_empty() || c.name.to_lowercase().contains(&query) {
                        let info = st.running_tunnels.get(&c.id).map(|(_, tel)| tel.as_ref());
                        let is_recon = st.reconnecting_tunnels.contains(&c.id);
                        if info.is_some() || is_recon {
                            tunnels_model_timer
                                .set_row_data(i, config_to_data(c, info, is_recon, false));
                        }
                        i += 1;
                    }
                }

                // Lazily refresh logs only when the modal is open and version changed
                if app.get_show_logs_prompt() {
                    let log_id = s2r(app.get_log_tunnel_id());
                    if let Some(logger) = st.tunnel_logs.get(&log_id) {
                        let ver = logger.version();
                        if ver != last_log_ver_timer.get() {
                            last_log_ver_timer.set(ver);
                            app.set_log_content(format_log_text(&logger.snapshot()));
                        }
                    }
                }
            }
        },
    );

    // Auto Connect
    let auto_connect_ids: Vec<String> = {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        st.configs
            .iter()
            .filter(|c| c.auto_connect)
            .map(|c| c.id.clone())
            .collect()
    };
    for id in auto_connect_ids {
        app.invoke_start_tunnel(r2s(&id), false);
    }

    // System Tray
    let _tray = AppTray::new().ok().inspect(|tray| {
        let app_weak_tray = app.as_weak();
        tray.on_show_window(move || {
            if let Some(app) = app_weak_tray.upgrade() {
                let _ = app.window().show();
            }
        });
        tray.on_quit(|| {
            slint::quit_event_loop().unwrap();
        });
    });

    let app_weak2 = app.as_weak();
    app.on_show_window(move || {
        if let Some(app) = app_weak2.upgrade() {
            let _ = app.window().show();
        }
    });

    app.window().show().unwrap_or_else(|e| {
        eprintln!("Fatal: Failed to show window: {}", e);
        std::process::exit(1);
    });
    if let Err(e) = app.run() {
        eprintln!("Fatal: Event loop error: {}", e);
        std::process::exit(1);
    }
}

fn update_auto_start(start_on_boot: bool) {
    if let Ok(exe_path) = std::env::current_exe()
        && let Some(exe_str) = exe_path.to_str()
    {
        let app_name = "rTunnel";
        let auto = auto_launcher::AutoLaunch::new(
            app_name,
            exe_str,
            auto_launcher::WindowsEnableMode::CurrentUser,
            &[] as &[&str],
        );
        if start_on_boot {
            let _ = auto.enable();
        } else {
            let _ = auto.disable();
        }
    }
}
