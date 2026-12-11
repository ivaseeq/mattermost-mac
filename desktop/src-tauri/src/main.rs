#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod policy;
#[cfg(target_os = "macos")]
mod webkit;

use policy::{WorkspaceAddress, launcher_document};
use serde::{Deserialize, Serialize};
use std::fs;
use std::sync::Mutex;
use std::time::Duration;
use tauri::async_runtime::Mutex as AsyncMutex;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::webview::{NewWindowResponse, WebviewWindow, WebviewWindowBuilder};
use tauri::{AppHandle, Manager, State, WebviewUrl, WindowEvent};
use url::Url;

const LAUNCHER: &str = "launcher";
const WORKSPACE: &str = "workspace";
const PRODUCT: &str = "Mattermost Workspace";
const LOCATION_FILE: &str = "workspace-address";
const ENHANCEMENTS: &[&str] = &[
    include_str!("../../enhancements/workspace.js"),
    include_str!("../../enhancements/reading.js"),
    include_str!("../../enhancements/composer.js"),
];

#[derive(Default)]
struct OpenWorkspace {
    opening: AsyncMutex<()>,
    address: Mutex<Option<WorkspaceAddress>>,
}

fn launcher(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    if let Some(window) = app.get_webview_window(LAUNCHER) {
        window.show()?;
        window.set_focus()?;
        return Ok(window);
    }
    WebviewWindowBuilder::new(app, LAUNCHER, WebviewUrl::App("index.html".into()))
        .title("Open Workspace")
        .inner_size(560.0, 420.0)
        .min_inner_size(440.0, 360.0)
        .center()
        .on_navigation(launcher_document)
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .devtools(false)
        .build()
}

#[derive(Serialize, Deserialize)]
struct SavedWorkspace {
    address: String,
    identity_providers: Vec<String>,
}

fn remembered(app: &AppHandle) -> Option<WorkspaceAddress> {
    let path = app.path().app_config_dir().ok()?.join(LOCATION_FILE);
    if fs::metadata(&path).ok()?.len() > 16_384 {
        return None;
    }
    let content = fs::read_to_string(path).ok()?;
    if let Ok(saved) = serde_json::from_str::<SavedWorkspace>(&content) {
        return WorkspaceAddress::parse(&saved.address)
            .ok()?
            .with_providers(saved.identity_providers)
            .ok();
    }
    WorkspaceAddress::parse(&content).ok()
}

fn remember(app: &AppHandle, address: &WorkspaceAddress) -> std::io::Result<()> {
    let directory = app.path().app_config_dir().map_err(std::io::Error::other)?;
    fs::create_dir_all(&directory)?;
    let pending = directory.join("workspace-address.pending");
    let saved = SavedWorkspace {
        address: address.url().to_string(),
        identity_providers: address.identity_providers(),
    };
    fs::write(&pending, serde_json::to_vec(&saved)?)?;
    fs::rename(pending, directory.join(LOCATION_FILE))
}

fn is_launcher(window: &WebviewWindow) -> bool {
    window.label() == LAUNCHER && window.url().is_ok_and(|url| launcher_document(&url))
}

#[tauri::command]
fn remembered_workspace(window: WebviewWindow) -> Result<Option<String>, &'static str> {
    if !is_launcher(&window) {
        return Err("Use the local workspace launcher.");
    }
    Ok(remembered(window.app_handle()).map(|address| address.url().to_string()))
}

#[tauri::command]
fn remembered_identity_providers(
    window: WebviewWindow,
    address: String,
) -> Result<Vec<String>, &'static str> {
    if !is_launcher(&window) {
        return Err("Use the local workspace launcher.");
    }
    let Some(saved) = remembered(window.app_handle()) else {
        return Ok(Vec::new());
    };
    let providers = if WorkspaceAddress::parse(&address)
        .is_ok_and(|candidate| candidate.url() == saved.url())
    {
        saved.identity_providers()
    } else {
        Vec::new()
    };
    Ok(providers)
}

#[tauri::command]
async fn open_workspace(
    address: String,
    identity_providers: Option<Vec<String>>,
    window: WebviewWindow,
    state: State<'_, OpenWorkspace>,
) -> Result<(), String> {
    if !is_launcher(&window) {
        return Err("Use the local workspace launcher.".into());
    }
    let address = WorkspaceAddress::parse(&address)?
        .with_providers(identity_providers.unwrap_or_default())?;
    let app = window.app_handle();
    let _opening = state
        .opening
        .try_lock()
        .map_err(|_| "A workspace is already opening.")?;
    let current = state
        .address
        .lock()
        .map_err(|_| "Could not open the workspace.")?
        .clone();
    if let Some(existing) = app.get_webview_window(WORKSPACE) {
        if current.as_ref() == Some(&address) {
            existing.show().map_err(|e| e.to_string())?;
            existing.set_focus().map_err(|e| e.to_string())?;
            window.hide().map_err(|e| e.to_string())?;
            return Ok(());
        }
        existing.destroy().map_err(|e| e.to_string())?;
        // Tauri removes the old label after processing the queued destruction event.
        tokio::time::timeout(Duration::from_secs(3), async {
            while app.get_webview_window(WORKSPACE).is_some() {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .map_err(|_| "The previous workspace is still closing. Try again.")?;
    }
    build_workspace(app, &address).map_err(|e| format!("Could not open the workspace: {e}"))?;
    if let Err(error) = remember(app, &address) {
        eprintln!("Could not save workspace address: {error}");
    }
    *state
        .address
        .lock()
        .map_err(|_| "Could not save the current workspace.")? = Some(address);
    window.hide().map_err(|e| e.to_string())
}

fn enhancement_scripts(address: &WorkspaceAddress) -> impl Iterator<Item = String> {
    let origin = serde_json::to_string(&address.url().origin().ascii_serialization())
        .expect("serialize origin");
    let base = serde_json::to_string(address.url().path()).expect("serialize installation path");
    let guard = format!(
        "if (window.top !== window || window.location.origin !== {origin}) return;
         const base = {base};
         const path = window.location.pathname;
         if (path !== base.slice(0, -1) && !path.startsWith(base)) return;"
    );
    ENHANCEMENTS
        .iter()
        .map(move |script| format!("(() => {{ {guard}\n{script}\n}})();"))
}

fn build_workspace(app: &AppHandle, address: &WorkspaceAddress) -> tauri::Result<()> {
    // Install the macOS delegate before the first remote load, including for an initial 30x.
    #[cfg(target_os = "macos")]
    let initial = Url::parse("about:blank").expect("static blank URL");
    #[cfg(not(target_os = "macos"))]
    let initial = address.url().clone();

    let mut builder = WebviewWindowBuilder::new(app, WORKSPACE, WebviewUrl::External(initial))
        .title(PRODUCT)
        .inner_size(1180.0, 800.0)
        .min_inner_size(640.0, 460.0)
        .center()
        .disable_drag_drop_handler()
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .devtools(false);
    for script in enhancement_scripts(address) {
        builder = builder.initialization_script(script);
    }
    #[cfg(not(target_os = "macos"))]
    let builder = builder.on_navigation({
        let address = address.clone();
        move |url| address.allows_document(url)
    });

    let window = builder.build()?;
    let app = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { .. } = event {
            let _ = launcher(&app);
        }
    });
    #[cfg(target_os = "macos")]
    if let Err(error) = webkit::install(&window, address.clone()) {
        let _ = window.destroy();
        return Err(error);
    }
    Ok(())
}

fn install_menu(app: &AppHandle) -> tauri::Result<()> {
    #[cfg(target_os = "macos")]
    let quit = PredefinedMenuItem::quit(app, None)?;
    #[cfg(not(target_os = "macos"))]
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let application = Submenu::with_items(
        app,
        PRODUCT,
        true,
        &[&PredefinedMenuItem::about(app, None, None)?, &quit],
    )?;
    let workspace = Submenu::with_items(
        app,
        "Workspace",
        true,
        &[
            &MenuItem::with_id(
                app,
                "launcher",
                "Open Workspace…",
                true,
                Some("CmdOrCtrl+Shift+O"),
            )?,
            &MenuItem::with_id(app, "reload", "Reload", true, Some("CmdOrCtrl+R"))?,
            &MenuItem::with_id(
                app,
                "browser",
                "Open in Browser",
                true,
                Some("CmdOrCtrl+Shift+B"),
            )?,
        ],
    )?;
    let edit = Submenu::with_items(
        app,
        "Edit",
        true,
        &[
            &PredefinedMenuItem::undo(app, None)?,
            &PredefinedMenuItem::redo(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::cut(app, None)?,
            &PredefinedMenuItem::copy(app, None)?,
            &PredefinedMenuItem::paste(app, None)?,
            &PredefinedMenuItem::select_all(app, None)?,
        ],
    )?;
    app.set_menu(Menu::with_items(app, &[&application, &workspace, &edit])?)?;
    Ok(())
}

fn selected_address(app: &AppHandle) -> Option<WorkspaceAddress> {
    app.state::<OpenWorkspace>()
        .address
        .lock()
        .ok()?
        .clone()
        .or_else(|| remembered(app))
}

fn menu_action(app: &AppHandle, id: &str) {
    match id {
        "quit" => app.exit(0),
        "launcher" => {
            let _ = launcher(app);
        }
        "reload" => {
            if let (Some(window), Some(address)) =
                (app.get_webview_window(WORKSPACE), selected_address(app))
            {
                if window.url().is_ok_and(|url| address.allows_document(&url)) {
                    let _ = window.reload();
                } else {
                    let _ = window.navigate(address.url().clone());
                }
            }
        }
        "browser" => {
            if let Some(address) = selected_address(app) {
                let _ = open::that_detached(address.url().as_str());
            }
        }
        _ => {}
    }
}

fn main() {
    tauri::Builder::default()
        .manage(OpenWorkspace::default())
        .invoke_handler(tauri::generate_handler![
            remembered_workspace,
            remembered_identity_providers,
            open_workspace
        ])
        .setup(|app| {
            install_menu(app.handle())?;
            launcher(app.handle())?;
            Ok(())
        })
        .on_menu_event(|app, event| menu_action(app, event.id().as_ref()))
        .run(tauri::generate_context!())
        .expect("run Mattermost Workspace");
}
