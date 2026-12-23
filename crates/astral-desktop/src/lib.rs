slint::include_modules!();

mod api;
mod donate;
mod donate_flow;
mod model;
mod tray;
mod update;
mod worker;

use anyhow::{Context, Result};
use slint::{Model, ModelRc, SharedString, VecModel};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc::unbounded_channel;

use api::Api;
use model::ViewState;
use tray::project_root;
use worker::{AppEvent, Command, LoginView};

pub fn run_ui(addr: Option<std::net::SocketAddr>, donations_enabled: bool) -> Result<()> {
    register_brand_font();
    let base = addr
        .map(|a| format!("http://{}", a))
        .or_else(|| std::env::var("ASTRAL_HUB_URL").ok())
        .or_else(|| std::env::var("ASTRAL_DESKTOP_URL").ok())
        .unwrap_or_else(|| "http://127.0.0.1:4319".to_string());
    let api = Api::new(base.clone()).context("gateway url")?;
    let (cmd_tx, cmd_rx) = unbounded_channel::<Command>();
    let (evt_tx, evt_rx) = unbounded_channel::<AppEvent>();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("tokio runtime")?;
    runtime.spawn(worker::run(
        api,
        cmd_tx.clone(),
        cmd_rx,
        evt_tx,
        donations_enabled,
    ));

    let ui = App::new().context("create Slint window")?;
    ui.set_connected(false);
    wire_callbacks(&ui, cmd_tx.clone());

    let ui_weak = ui.as_weak();
    runtime.spawn(async move {
        let mut events = evt_rx;
        while let Some(event) = events.recv().await {
            let weak = ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    apply(&ui, event);
                }
            });
        }
    });

    // tray is optional: some windows sessions reject the icon; never abort the app.
    match AstralTray::new() {
        Ok(tray) => {
            {
                let handle = ui.as_weak();
                tray.on_show_requested(move || {
                    if let Some(ui) = handle.upgrade() {
                        let _ = ui.show();
                        ui.invoke_refresh();
                    }
                });
            }
            {
                let tx = cmd_tx.clone();
                tray.on_refresh_requested(move || {
                    let _ = tx.send(Command::Refresh);
                    let _ = tx.send(Command::RefreshModels);
                });
            }
            {
                let tx = cmd_tx.clone();
                tray.on_start_requested(move || {
                    let _ = tx.send(Command::Launch {
                        args: vec!["--no-ui".to_string()],
                    });
                });
            }
            {
                let tx = cmd_tx.clone();
                tray.on_stop_requested(move || {
                    let _ = tx.send(Command::Launch {
                        args: vec!["--stop-daemon".to_string()],
                    });
                });
            }
            {
                let root = project_root();
                let quitting = Arc::new(AtomicBool::new(false));
                tray.on_quit_requested(move || begin_shutdown(root.clone(), quitting.clone()));
            }
            if let Err(error) = tray.show() {
                trace(format!("system tray unavailable: {error:#}"));
            }
            std::mem::forget(tray);
        }
        Err(error) => trace(format!("system tray unavailable: {error:#}")),
    }
    ui.window()
        .on_close_requested(|| slint::CloseRequestResponse::HideWindow);
    // show explicitly so the window is visible even without a tray.
    let _ = ui.show();
    #[cfg(windows)]
    set_window_icon();

    ui.run().context("Slint event loop")?;
    Ok(())
}

/// windows leaves the title icon blank; load resource id 1 and set it.
#[cfg(windows)]
fn set_window_icon() {
    use std::sync::atomic::{AtomicIsize, Ordering};

    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, TRUE};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, LoadImageW,
        SendMessageW, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, WM_SETICON,
    };

    static TARGET: AtomicIsize = AtomicIsize::new(0);

    unsafe extern "system" fn find(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let pid = lparam as u32;
        let mut owner: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut owner);
        if owner != pid {
            return TRUE;
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return TRUE;
        }
        let mut buf = vec![0u16; len as usize + 1];
        let read = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        let title = String::from_utf16_lossy(&buf[..read.max(0) as usize]);
        if title.contains("Astral Hub") {
            TARGET.store(hwnd as isize, Ordering::SeqCst);
            return 0;
        }
        TRUE
    }

    std::thread::spawn(move || {
        let pid = std::process::id();
        // the win32 window appears a moment after show(); poll briefly.
        for _ in 0..100 {
            TARGET.store(0, Ordering::SeqCst);
            unsafe {
                EnumWindows(Some(find), pid as LPARAM);
            }
            let raw = TARGET.load(Ordering::SeqCst);
            if raw != 0 {
                let hwnd = raw as HWND;
                unsafe {
                    let module = GetModuleHandleW(std::ptr::null());
                    // resource id 1 is the app icon embedded into astrald.exe.
                    let resource = 1 as *const u16;
                    let big = LoadImageW(
                        module,
                        resource,
                        IMAGE_ICON,
                        0,
                        0,
                        LR_DEFAULTSIZE | LR_SHARED,
                    );
                    let small = LoadImageW(module, resource, IMAGE_ICON, 16, 16, LR_SHARED);
                    if !big.is_null() {
                        SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, big as isize);
                    }
                    if !small.is_null() {
                        SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, small as isize);
                    }
                }
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    });
}

fn wire_callbacks(ui: &App, tx: tokio::sync::mpsc::UnboundedSender<Command>) {
    let send = Arc::new(tx);

    {
        let tx = send.clone();
        ui.on_refresh(move || {
            trace("command refresh");
            let _ = tx.send(Command::Refresh);
            let _ = tx.send(Command::RefreshModels);
        });
    }
    {
        let tx = send.clone();
        let handle = ui.as_weak();
        ui.on_navigate(move |page| {
            if let Some(ui) = handle.upgrade() {
                ui.set_page(page);
            }
            trace(format!("navigate page={page}"));
            if page == 3 {
                let _ = tx.send(Command::RefreshModels);
            }
            if page == 8 {
                let _ = tx.send(Command::MarkConsoleRead);
            }
            if page == 11 {
                // the donate page needs limits/presets; fetched lazily and only once.
                let _ = tx.send(Command::RefreshDonateConfig);
            }
        });
    }
    {
        let tx = send.clone();
        ui.on_check_warps(move || {
            let _ = tx.send(Command::CheckWarps);
        });
    }
    {
        let tx = send.clone();
        ui.on_rotate_all_warps(move || {
            let _ = tx.send(Command::RotateAllWarps);
        });
    }
    {
        let tx = send.clone();
        ui.on_console_clear(move || {
            let _ = tx.send(Command::ClearConsole);
        });
    }
    {
        let tx = send.clone();
        ui.on_console_read(move || {
            let _ = tx.send(Command::MarkConsoleRead);
        });
    }
    {
        let tx = send.clone();
        ui.on_rotate_warp(move |id| {
            let _ = tx.send(Command::Warp {
                id: id.to_string(),
                action: "rotate".to_string(),
            });
        });
    }
    {
        let tx = send.clone();
        ui.on_remove_warp(move |id| {
            let _ = tx.send(Command::RemoveWarp { id: id.to_string() });
        });
    }
    {
        let tx = send.clone();
        ui.on_add_warp(move || {
            let _ = tx.send(Command::AddWarp);
        });
    }
    {
        let tx = send.clone();
        ui.on_toggle_account(move |id| {
            let _ = tx.send(Command::ToggleAccount(id.to_string()));
        });
    }
    {
        let tx = send.clone();
        ui.on_test_account(move |id| {
            let _ = tx.send(Command::TestAccount(id.to_string()));
        });
    }
    {
        let tx = send.clone();
        ui.on_create_account(move |provider, label, credential, route| {
            let _ = tx.send(Command::CreateAccount {
                provider: provider.to_string(),
                label: label.to_string(),
                credential: credential.to_string(),
                route: route.to_string(),
            });
        });
    }
    {
        let tx = send.clone();
        ui.on_set_account_route(move |id, route| {
            let _ = tx.send(Command::SetAccountRoute {
                id: id.to_string(),
                route: route.to_string(),
            });
        });
    }
    {
        let tx = send.clone();
        ui.on_set_account_strategy(move |provider, round_robin| {
            let _ = tx.send(Command::SetAccountStrategy {
                provider: provider.to_string(),
                round_robin,
            });
        });
    }
    {
        let tx = send.clone();
        ui.on_rename_account(move |id, label| {
            let _ = tx.send(Command::RenameAccount {
                id: id.to_string(),
                label: label.to_string(),
            });
        });
    }
    {
        let tx = send.clone();
        ui.on_delete_account(move |id| {
            let _ = tx.send(Command::DeleteAccount(id.to_string()));
        });
    }
    {
        let tx = send.clone();
        ui.on_account_filter(move |query| {
            let _ = tx.send(Command::FilterAccounts(query.to_string()));
        });
    }
    {
        let tx = send.clone();
        ui.on_model_filter_provider(move |provider| {
            let _ = tx.send(Command::FilterModelProvider(provider.to_string()));
        });
    }
    {
        let tx = send.clone();
        ui.on_model_filter_free(move |free_only| {
            let _ = tx.send(Command::FilterModelFree(free_only));
        });
    }
    {
        let tx = send.clone();
        ui.on_model_search(move |query| {
            let _ = tx.send(Command::FilterModelQuery(query.to_string()));
        });
    }
    {
        let handle = ui.as_weak();
        ui.on_model_selected(move |value| {
            if let Some(ui) = handle.upgrade() {
                let options = ui.get_pg_options();
                for index in 0..options.row_count() {
                    if options.row_data(index).as_deref() == Some(value.as_str()) {
                        ui.set_pg_index(index as i32);
                        break;
                    }
                }
            }
        });
    }
    {
        let handle = ui.as_weak();
        ui.on_pg_search(move |query| {
            if let Some(ui) = handle.upgrade() {
                ui.set_pg_query(query);
                refilter_playground(&ui);
            }
        });
    }
    {
        let handle = ui.as_weak();
        ui.on_combo_search(move |query| {
            if let Some(ui) = handle.upgrade() {
                ui.set_combo_query(query);
                rebuild_combo(&ui);
            }
        });
    }
    {
        let handle = ui.as_weak();
        ui.on_combo_toggle(move |id| {
            if let Some(ui) = handle.upgrade() {
                toggle_combo_id(&ui, id.as_str());
            }
        });
    }
    {
        let tx = send.clone();
        let handle = ui.as_weak();
        ui.on_combo_save(move |name, round_robin, original| {
            let Some(ui) = handle.upgrade() else { return };
            let selected = ui.get_combo_selected_ids();
            let models: Vec<String> = (0..selected.row_count())
                .filter_map(|i| selected.row_data(i))
                .map(|value| value.to_string())
                .collect();
            let _ = tx.send(Command::SaveCombo {
                name: name.to_string(),
                round_robin,
                models: models.join("\n"),
                original: original.to_string(),
            });
        });
    }
    {
        let tx = send.clone();
        ui.on_combo_delete(move |name| {
            let _ = tx.send(Command::DeleteCombo(name.to_string()));
        });
    }
    {
        let handle = ui.as_weak();
        ui.on_combo_move(move |id, delta| {
            if let Some(ui) = handle.upgrade() {
                move_combo_id(&ui, id.as_str(), delta);
            }
        });
    }
    {
        let tx = send.clone();
        ui.on_token_toggle_saver(move |value| {
            let _ = tx.send(Command::SetTokenSaver(value));
        });
    }
    {
        let tx = send.clone();
        ui.on_token_toggle_rea(move |value| {
            let _ = tx.send(Command::SetTokenRea(value));
        });
    }
    {
        let tx = send.clone();
        ui.on_token_toggle_prompt_patch(move |value| {
            let _ = tx.send(Command::SetTokenPromptPatch(value));
        });
    }
    {
        let tx = send.clone();
        ui.on_token_save_prompt_patch(move |text| {
            let _ = tx.send(Command::SetTokenPromptPatchText(text.to_string()));
        });
    }
    {
        let handle = ui.as_weak();
        ui.on_combo_new(move || {
            if let Some(ui) = handle.upgrade() {
                ui.set_combo_selected_ids(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
                ui.set_combo_name("".into());
                ui.set_combo_round_robin(false);
                ui.set_combo_original("".into());
                rebuild_combo(&ui);
            }
        });
    }
    {
        let handle = ui.as_weak();
        ui.on_combo_edit(move |index| {
            if let Some(ui) = handle.upgrade() {
                if index < 0 {
                    return;
                }
                let combos = ui.get_combos();
                if let Some(combo) = combos.row_data(index as usize) {
                    let ids: Vec<SharedString> = combo
                        .models
                        .as_str()
                        .split(", ")
                        .filter(|part| !part.is_empty())
                        .map(SharedString::from)
                        .collect();
                    ui.set_combo_selected_ids(ModelRc::new(VecModel::from(ids)));
                    ui.set_combo_name(combo.name.clone());
                    ui.set_combo_round_robin(combo.strategy.as_str() == "round-robin");
                    ui.set_combo_original(combo.name.clone());
                    rebuild_combo(&ui);
                }
            }
        });
    }
    {
        let handle = ui.as_weak();
        ui.on_playground_stream(move |stream| {
            if let Some(ui) = handle.upgrade() {
                ui.set_pg_stream(stream);
            }
        });
    }
    {
        let handle = ui.as_weak();
        ui.on_playground_temperature(move |temperature| {
            if let Some(ui) = handle.upgrade() {
                ui.set_pg_temperature(temperature);
            }
        });
    }
    {
        let tx = send.clone();
        let handle = ui.as_weak();
        ui.on_playground_send(move |system, message| {
            let Some(ui) = handle.upgrade() else { return };
            let options = ui.get_pg_options();
            let index = ui.get_pg_index().max(0) as usize;
            let model = options
                .row_data(index)
                .map(|value| value.to_string())
                .unwrap_or_default();
            if model.is_empty() {
                ui.set_pg_error("No model available".into());
                return;
            }
            ui.set_pg_output("".into());
            ui.set_pg_error("".into());
            ui.set_pg_meta("connecting…".into());
            ui.set_pg_running(true);
            let _ = tx.send(Command::Playground {
                model,
                system: system.to_string(),
                message: message.to_string(),
                stream: ui.get_pg_stream(),
                temperature: ui.get_pg_temperature(),
            });
        });
    }
    {
        let tx = send.clone();
        ui.on_playground_cancel(move || {
            let _ = tx.send(Command::CancelPlayground);
        });
    }
    {
        let tx = send.clone();
        ui.on_requests_status(move |status| {
            let _ = tx.send(Command::FilterRequests(status));
        });
    }
    {
        let tx = send.clone();
        ui.on_requests_clear(move || {
            let _ = tx.send(Command::ClearRequests);
        });
    }
    {
        let tx = send.clone();
        ui.on_settings_save(
            move |port, route, warp, fallback, attempts, body, gateway_key| {
                let _ = tx.send(Command::SaveSettings {
                    port: port.to_string(),
                    route: route.to_string(),
                    warp: warp.to_string(),
                    fallback,
                    attempts: attempts.to_string(),
                    body_mb: body.to_string(),
                    gateway_key: gateway_key.to_string(),
                });
            },
        );
    }
    {
        let tx = send.clone();
        ui.on_custom_add(move |id, name, url, key| {
            let _ = tx.send(Command::AddCustomProvider {
                id: id.to_string(),
                name: name.to_string(),
                base_url: url.to_string(),
                api_key: key.to_string(),
            });
        });
    }
    {
        let tx = send.clone();
        ui.on_custom_remove(move |id| {
            let _ = tx.send(Command::RemoveCustomProvider(id.to_string()));
        });
    }
    {
        let tx = send.clone();
        ui.on_clear_gateway_key(move || {
            let _ = tx.send(Command::ClearGatewayKey);
        });
    }
    {
        let tx = send.clone();
        ui.on_export_config(move || {
            let _ = tx.send(Command::ExportConfig);
        });
    }
    {
        let tx = send.clone();
        let handle = ui.as_weak();
        ui.on_login_opencode(move || {
            if let Some(ui) = handle.upgrade() {
                ui.set_create_open(false);
                ui.set_login_open(true);
                ui.set_login_busy(true);
                ui.set_login_ok(false);
                ui.set_login_provider("opencode".into());
                ui.set_login_status("starting…".into());
                ui.set_login_message("Requesting gateway login…".into());
                ui.set_login_url("".into());
                ui.set_login_code("".into());
            }
            let _ = tx.send(Command::Login("opencode".to_string()));
        });
    }
    {
        let tx = send.clone();
        let handle = ui.as_weak();
        ui.on_sign_in(move |provider| {
            let provider = provider.to_string();
            if let Some(ui) = handle.upgrade() {
                ui.set_create_open(false);
                ui.set_login_open(true);
                ui.set_login_busy(true);
                ui.set_login_ok(false);
                ui.set_login_provider(provider.clone().into());
                ui.set_login_status("starting…".into());
                ui.set_login_message("Requesting gateway login…".into());
                ui.set_login_url("".into());
                ui.set_login_code("".into());
            }
            let _ = tx.send(Command::Login(provider));
        });
    }
    {
        let tx = send.clone();
        let handle = ui.as_weak();
        ui.on_cancel_login(move || {
            let provider = handle
                .upgrade()
                .map(|ui| ui.get_login_provider().to_string())
                .unwrap_or_default();
            if !provider.is_empty() {
                let _ = tx.send(Command::CancelLogin(provider));
            }
        });
    }
    {
        let tx = send.clone();
        ui.on_donate_create(move |amount, name, message| {
            // validation happens in the worker; send the raw text so it can report errors.
            let _ = tx.send(Command::CreateDonation {
                amount: amount.to_string(),
                name: name.to_string(),
                message: message.to_string(),
            });
        });
    }
    {
        let tx = send.clone();
        ui.on_donate_refresh(move || {
            let _ = tx.send(Command::RefreshDonation);
        });
    }
    {
        let tx = send.clone();
        ui.on_donate_clear(move || {
            let _ = tx.send(Command::ClearDonation);
        });
    }
    {
        let tx = send.clone();
        ui.on_donate_repair(move || {
            let _ = tx.send(Command::RepairDonateStore);
        });
    }
    {
        ui.on_donate_copy(move |text| {
            copy_to_clipboard(text.as_str());
        });
    }
    {
        let tx = send.clone();
        ui.on_dismiss_update(move |open, url, version| {
            let _ = tx.send(Command::DismissUpdate {
                version: version.to_string(),
                open,
                url: url.to_string(),
            });
        });
    }
}

fn begin_shutdown(root: std::path::PathBuf, quitting: Arc<AtomicBool>) {
    if quitting.swap(true, Ordering::SeqCst) {
        return;
    }
    trace("stopping daemon, bridge and WARP");
    std::thread::spawn(move || {
        tray::shutdown(&root);
        let _ = slint::invoke_from_event_loop(|| {
            let _ = slint::quit_event_loop();
        });
    });
}

pub(crate) fn open_url(url: &str) {
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = std::process::Command::new("open");
        command.arg(url);
        command
    };
    #[cfg(windows)]
    let mut command = {
        // the empty arg is the window title, so the url is never a command.
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", "", url]);
        command
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let mut command = {
        let mut command = std::process::Command::new("true");
        command
    };
    no_console(&mut command);
    let _ = command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn trace(message: impl AsRef<str>) {
    if std::env::var_os("ASTRAL_DESKTOP_TRACE").is_some() {
        eprintln!("astral-desktop: {}", message.as_ref());
    }
}

// keep helper subprocesses from flashing a console on a windows gui build.
#[cfg(windows)]
fn no_console(command: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    command.creation_flags(0x0800_0000);
}

#[cfg(not(windows))]
fn no_console(_command: &mut std::process::Command) {}

/// dbus hints payload; urgency 0 low, 1 normal, 2 critical.
#[cfg(any(target_os = "linux", test))]
fn notify_hints(level: &str) -> String {
    let urgency = match level {
        "error" => 2,
        "warn" => 1,
        _ => 0,
    };
    format!("{{'urgency': <byte {urgency}>}}")
}

/// slint has no native notifications; use freedesktop over dbus (libnotify is often broken).
#[cfg(target_os = "linux")]
fn os_notify(level: &str, message: &str) {
    let hints = notify_hints(level);
    let spawned = std::process::Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.Notifications",
            "--object-path",
            "/org/freedesktop/Notifications",
            "--method",
            "org.freedesktop.Notifications.Notify",
            "Astral Hub",
            "0",
            "",
            "Astral Hub",
            message,
            "[]",
            &hints,
            "6000",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if spawned.is_err() {
        let _ = std::process::Command::new("notify-send")
            .args(["-a", "Astral Hub", "Astral Hub", message])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn os_notify(level: &str, message: &str) {
    let _ = (level, message);
}

/// windows toast via powershell. the app id is registered under the current
/// user so the toast shows as Astral Hub, with the powershell id as a fallback
/// for hosts where the registration is ignored.
#[cfg(windows)]
fn os_notify(level: &str, message: &str) {
    // keep the interpolated text single-line and quote-safe for powershell.
    let text = message
        .replace('\'', "''")
        .replace(['\r', '\n', '\t'], " ")
        .chars()
        .take(400)
        .collect::<String>();
    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType=WindowsRuntime] | Out-Null; \
         $t = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
         $x = $t.GetElementsByTagName('text'); \
         $x.Item(0).AppendChild($t.CreateTextNode('Astral Hub')) | Out-Null; \
         $x.Item(1).AppendChild($t.CreateTextNode('{text}')) | Out-Null; \
         $n = [Windows.UI.Notifications.ToastNotification]::new($t); \
         $appId = 'AstralHub'; \
         $key = \"HKCU:\\SOFTWARE\\Classes\\AppUserModelId\\$appId\"; \
         New-Item -Path $key -Force | Out-Null; \
         Set-ItemProperty -Path $key -Name DisplayName -Value 'Astral Hub'; \
         try {{ [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($appId).Show($n) }} \
         catch {{ [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('{{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}}\\WindowsPowerShell\\v1.0\\powershell.exe').Show($n) }}"
    );
    let mut command = std::process::Command::new("powershell.exe");
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-WindowStyle",
        "Hidden",
        "-Command",
        &script,
    ]);
    no_console(&mut command);
    let _ = command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let _ = level;
}

fn register_brand_font() {
    // register the bundled brand font so `font-family: "Righteous"` resolves.
    let font_data = include_bytes!("../../../ui/fonts/Righteous-Regular.ttf");
    let blob = slint::fontique_012::fontique::Blob::new(std::sync::Arc::new(font_data.to_vec()));
    let mut collection = slint::fontique_012::shared_collection();
    let _ = collection.register_fonts(blob, None);
    let _ = slint::fontique_012::set_shared_collection(collection);
}

fn apply(ui: &App, event: AppEvent) {
    match event {
        AppEvent::State(view) => apply_state(ui, *view),
        AppEvent::Offline(message) => {
            trace(format!("offline: {message}"));
            ui.set_connected(false);
            ui.set_notice(format!("gateway offline: {message}").into());
            ui.set_login_status(format!("gateway offline: {message}").into());
        }
        AppEvent::Notice(message) => {
            ui.set_notice(message.clone().into());
            ui.set_login_status(message.into());
        }
        AppEvent::Notify { level, message } => {
            ui.set_notice(message.clone().into());
            os_notify(&level, &message);
        }
        AppEvent::Login(view) => apply_login(ui, view),
        AppEvent::PlaygroundDelta(delta) => {
            let output = format!("{}{}", ui.get_pg_output(), delta);
            ui.set_pg_output(output.into());
            ui.set_pg_running(true);
        }
        AppEvent::PlaygroundDone { meta, error } => {
            ui.set_pg_running(false);
            ui.set_pg_meta(meta.into());
            ui.set_pg_error(error.into());
        }
        AppEvent::Donate(view) => apply_donate(ui, view),
        AppEvent::Update(info) => {
            ui.set_update_open(true);
            ui.set_update_current(format!("v{}", info.current).into());
            ui.set_update_latest(format!("v{}", info.latest).into());
            ui.set_update_name(info.release_name.clone().unwrap_or_default().into());
            ui.set_update_url(info.html_url.clone().into());
            ui.set_update_version(info.latest.clone().into());
        }
    }
}

fn apply_donate(ui: &App, view: model::DonateView) {
    let show_pay_card = view.show_pay_card;
    if !view.amount.is_empty() {
        ui.set_donate_amount(view.amount.clone().into());
    }
    ui.set_donate_status(view.status_label().into());
    ui.set_donate_copy_paste(view.copy_paste.clone().into());
    ui.set_donate_paid(view.paid);
    ui.set_donate_has_charge(show_pay_card);
    ui.set_donate_success(view.success);
    ui.set_donate_blocked(view.blocked);
    ui.set_donate_busy(view.busy);
    ui.set_donate_enabled(view.enabled);
    ui.set_donate_stats(view.stats.clone().into());
    if !view.presets.is_empty() {
        ui.set_donate_presets(ModelRc::new(VecModel::from(view.presets.clone())));
    }
    if show_pay_card {
        if let Some(image) = qr_image(&view.qr_base64) {
            ui.set_donate_qr(image);
        }
    } else {
        ui.set_donate_qr(Default::default());
    }
}

// decode the worker's base64 qr (raw or data uri) into a slint image, via a temp file.
fn qr_image(encoded: &str) -> Option<slint::Image> {
    let bytes = crate::donate::decode_qr(encoded).ok()?;
    let ext = if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "jpg"
    } else {
        "png"
    };
    let path = std::env::temp_dir().join(format!("astral-donate-qr.{ext}"));
    std::fs::write(&path, bytes).ok()?;
    slint::Image::load_from_path(&path).ok()
}

#[cfg(test)]
mod qr_render_tests {
    use super::qr_image;

    // well-known 1x1 transparent png.
    const PNG_1X1_B64: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAEElEQVR4nGNgYGD4D8UQBgAd9AP9yOH2qAAAAABJRU5ErkJggg==";

    #[test]
    fn qr_data_uri_decodes_to_a_loadable_slint_image() {
        let uri = format!("data:image/png;base64,{PNG_1X1_B64}");
        let image = qr_image(&uri).expect("valid png data uri must load as a slint image");
        assert!(image.size().width > 0 && image.size().height > 0);
        // raw base64 (no data uri prefix) works too.
        assert!(qr_image(PNG_1X1_B64).is_some());
    }

    #[test]
    fn invalid_qr_does_not_panic_and_returns_none() {
        assert!(qr_image("").is_none());
        assert!(qr_image("not base64!!").is_none());
        assert!(qr_image("data:image/png;base64,").is_none());
        assert!(qr_image("data:text/plain;base64,AAAA").is_none());
    }
}

// best-effort clipboard write across desktop sessions.
fn copy_to_clipboard(text: &str) {
    use std::process::{Command, Stdio};
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (program, args) in candidates {
        let child = Command::new(program)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = child {
            if let Some(stdin) = child.stdin.as_mut() {
                use std::io::Write;
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
            return;
        }
    }
    #[cfg(windows)]
    {
        let _ = Command::new("cmd")
            .args(["/C", "clip"])
            .stdin(Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                if let Some(stdin) = child.stdin.as_mut() {
                    use std::io::Write;
                    let _ = stdin.write_all(text.as_bytes());
                }
                child.wait()
            });
    }
}

fn provider_display_name(provider: &str) -> String {
    match provider {
        "opencode" => "OpenCode",
        "tokenharbor" => "Token Harbor",
        "nvidia" => "NVIDIA NIM",
        "sandbase" => "SandBase",
        "tokenrouter" => "TokenRouter",
        "ccode" => "CCode",
        other => other,
    }
    .to_string()
}

fn apply_login(ui: &App, view: LoginView) {
    let name = provider_display_name(&view.provider);
    trace(format!(
        "login provider={} status={} done={}",
        view.provider, view.status, view.done
    ));
    let open = ui.get_login_open();
    ui.set_login_provider(view.provider.clone().into());
    ui.set_login_title(format!("Sign in with {name}").into());
    ui.set_login_message(view.message.clone().into());
    ui.set_login_url(view.url.clone().into());
    ui.set_login_code(view.code.clone().into());
    ui.set_login_busy(!view.done);
    ui.set_login_ok(view.ok);
    ui.set_login_status(view.message.into());
    if view.done {
        if view.ok {
            ui.set_notice(format!("Signed in with {name}").into());
        }
        // keep the modal open so the user can see the result.
        if open {
            ui.set_login_open(true);
        }
    } else if open {
        ui.set_login_open(true);
    }
}

/// rebuild the playground model list from the full list, filtered by search.
fn refilter_playground(ui: &App) {
    let full = ui.get_model_names();
    let query = ui.get_pg_query().trim().to_lowercase();
    let mut options: Vec<SharedString> = Vec::new();
    for index in 0..full.row_count() {
        if let Some(name) = full.row_data(index) {
            if query.is_empty() || name.as_str().to_lowercase().contains(&query) {
                options.push(name);
            }
        }
    }
    let count = options.len();
    ui.set_pg_options(ModelRc::new(VecModel::from(options)));
    let index = ui.get_pg_index().max(0) as usize;
    if count == 0 || index >= count {
        ui.set_pg_index(0);
    }
}

fn entry_to_slint(entry: &model::CatalogEntry, selected: bool) -> ComboEntry {
    ComboEntry {
        id: entry.id.clone().into(),
        label: entry.label.clone().into(),
        provider: entry.provider.clone().into(),
        context: model::tokens(entry.context).into(),
        output: model::tokens(entry.output).into(),
        selected,
    }
}

/// rebuild the combo picker and selected-models showcase from the catalog.
fn rebuild_combo(ui: &App) {
    let full = ui.get_combo_catalog_full();
    let selected_ids = ui.get_combo_selected_ids();
    let ids: Vec<String> = (0..selected_ids.row_count())
        .filter_map(|i| selected_ids.row_data(i))
        .map(|value| value.to_string())
        .collect();
    let query = ui.get_combo_query().trim().to_lowercase();
    let mut catalog: Vec<ComboEntry> = Vec::new();
    let mut selected: Vec<ComboEntry> = Vec::new();
    for index in 0..full.row_count() {
        if let Some(mut entry) = full.row_data(index) {
            let is_selected = ids.iter().any(|id| id == entry.id.as_str());
            entry.selected = is_selected;
            if is_selected {
                selected.push(entry.clone());
            }
            let matches = query.is_empty()
                || entry.label.as_str().to_lowercase().contains(&query)
                || entry.id.as_str().to_lowercase().contains(&query);
            if matches {
                catalog.push(entry);
            }
        }
    }
    // showcase keeps selection order.
    selected.sort_by_key(|entry| {
        ids.iter()
            .position(|id| id == entry.id.as_str())
            .unwrap_or(usize::MAX)
    });
    ui.set_combo_catalog(ModelRc::new(VecModel::from(catalog)));
    ui.set_combo_selected(ModelRc::new(VecModel::from(selected)));
}

/// move a selected model in the combo order; `combo_selected_ids` order is the try order.
fn move_combo_id(ui: &App, id: &str, delta: i32) {
    let current = ui.get_combo_selected_ids();
    let mut ids: Vec<SharedString> = (0..current.row_count())
        .filter_map(|i| current.row_data(i))
        .collect();
    let Some(position) = ids.iter().position(|value| value.as_str() == id) else {
        return;
    };
    let target = (position as i64 + delta as i64).clamp(0, ids.len() as i64 - 1) as usize;
    if target == position {
        return;
    }
    let moved = ids.remove(position);
    ids.insert(target, moved);
    ui.set_combo_selected_ids(ModelRc::new(VecModel::from(ids)));
    rebuild_combo(ui);
}

fn toggle_combo_id(ui: &App, id: &str) {
    let current = ui.get_combo_selected_ids();
    let mut ids: Vec<SharedString> = (0..current.row_count())
        .filter_map(|i| current.row_data(i))
        .collect();
    if let Some(position) = ids.iter().position(|value| value.as_str() == id) {
        ids.remove(position);
    } else {
        ids.push(id.into());
    }
    ui.set_combo_selected_ids(ModelRc::new(VecModel::from(ids)));
    rebuild_combo(ui);
}

fn apply_state(ui: &App, view: ViewState) {
    ui.set_notice("".into());
    trace(format!(
        "state accounts={} models={} requests={} connected={}",
        view.accounts.len(),
        view.models.len(),
        view.requests.len(),
        view.connected,
    ));
    ui.set_accounts(ModelRc::new(VecModel::from(view.accounts)));
    ui.set_requests(ModelRc::new(VecModel::from(view.requests)));
    ui.set_console(ModelRc::new(VecModel::from(view.console)));
    ui.set_notifications(ModelRc::new(VecModel::from(view.notifications)));
    ui.set_console_unread(view.console_unread);
    ui.set_warps(ModelRc::new(VecModel::from(view.warps)));
    ui.set_models(ModelRc::new(VecModel::from(view.models)));
    ui.set_token_saver(view.token_saver);
    ui.set_token_rea_patch(view.token_rea_patch);
    ui.set_token_prompt_patch(view.token_prompt_patch);
    // the draft is kept while the user types; only a save sends it to the daemon.
    if !ui.get_prompt_patch_dirty() {
        ui.set_prompt_patch_text(view.token_prompt_patch_text.into());
    }

    let names: Vec<SharedString> = view
        .model_names
        .into_iter()
        .map(SharedString::from)
        .collect();
    ui.set_model_names(ModelRc::new(VecModel::from(names)));
    let full_catalog: Vec<ComboEntry> = view
        .catalog
        .into_iter()
        .map(|entry| entry_to_slint(&entry, false))
        .collect();
    ui.set_combo_catalog_full(ModelRc::new(VecModel::from(full_catalog)));
    ui.set_combos(ModelRc::new(VecModel::from(view.combos)));
    refilter_playground(ui);
    rebuild_combo(ui);

    ui.set_connected(view.connected);
    ui.set_model_filter(view.model_filter.into());
    ui.set_model_free_only(view.model_free_only);
    ui.set_provider_strategies(ModelRc::new(VecModel::from(view.provider_strategies)));
    ui.set_request_filter(view.request_filter);
    ui.set_version(view.version.into());
    ui.set_requests_value(view.requests_value.into());
    ui.set_success_value(view.success_value.into());
    ui.set_inflight_value(view.inflight_value.into());
    ui.set_p95_value(view.p95_value.into());
    ui.set_uptime(view.uptime.into());
    ui.set_ram(view.rss.into());
    ui.set_bridge(view.bridge.into());
    ui.set_bridge_up(view.bridge_up);
    ui.set_bind(view.bind.into());
    ui.set_models_updated(chrono::Local::now().format("%H:%M:%S").to_string().into());
    ui.set_config_path(view.config_path.into());

    let provider_names: Vec<SharedString> = view
        .provider_names
        .into_iter()
        .map(SharedString::from)
        .collect();
    ui.set_provider_names(ModelRc::new(VecModel::from(provider_names)));
    let provider_ids: Vec<SharedString> = view
        .provider_ids
        .into_iter()
        .map(SharedString::from)
        .collect();
    ui.set_provider_ids(ModelRc::new(VecModel::from(provider_ids)));
    ui.set_custom_providers(ModelRc::new(VecModel::from(view.custom_providers)));

    if let Some(settings) = view.settings {
        ui.set_setting_port(settings.port);
        ui.set_setting_default_route(settings.default_route);
        ui.set_setting_default_warp(settings.default_warp);
        ui.set_setting_fallback(settings.fallback_direct);
        ui.set_setting_max_attempts(settings.max_attempts);
        ui.set_setting_max_body(settings.max_body_mb);
        ui.set_setting_gateway_key(settings.gateway_key);
        ui.set_setting_gateway_key_set(settings.gateway_key_set);
        ui.set_config_path(settings.config_path);
        ui.set_config_version(settings.config_version);
    }
}

#[cfg(test)]
mod tests {
    use super::notify_hints;

    #[test]
    fn notification_urgency_tracks_level() {
        assert_eq!(notify_hints("error"), "{'urgency': <byte 2>}");
        assert_eq!(notify_hints("warn"), "{'urgency': <byte 1>}");
        assert_eq!(notify_hints("info"), "{'urgency': <byte 0>}");
    }
}
