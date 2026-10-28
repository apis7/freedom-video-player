use tauri::{Manager, Runtime};

#[tauri::command]
pub async fn set_fullscreen<R: Runtime>(
    app: tauri::AppHandle<R>,
    fullscreen: bool,
) -> Result<(), String> {
    let win = app
        .get_webview_window("main")
        .ok_or_else(|| "main window not found".to_string())?;
    let before = win.is_fullscreen().ok();
    let res = win
        .set_fullscreen(fullscreen)
        .map_err(|e| format!("set_fullscreen failed: {e}"));
    crate::log!(
        "window",
        "set_fullscreen({fullscreen}) before={before:?} result={res:?} after={:?} size={:?}",
        win.is_fullscreen().ok(),
        win.outer_size().ok()
    );
    res
}

#[tauri::command]
pub async fn is_fullscreen<R: Runtime>(app: tauri::AppHandle<R>) -> Result<bool, String> {
    let win = app
        .get_webview_window("main")
        .ok_or_else(|| "main window not found".to_string())?;
    win.is_fullscreen().map_err(|e| format!("is_fullscreen failed: {e}"))
}

/// Resize the intermediate window that libmpv renders into, to the given
/// pixel rect relative to the Tauri main client area. All values are physical
/// pixels (frontend multiplies CSS pixels by devicePixelRatio).
#[tauri::command]
pub async fn set_video_area<R: Runtime>(
    _app: tauri::AppHandle<R>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        crate::playback::video_subclass::resize_intermediate(x, y, width, height);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (x, y, width, height);
    }
    Ok(())
}

/// Enable/disable cursor auto-hide over the libmpv video surface. The
/// frontend turns this on while in fullscreen and playing, so the mouse
/// disappears after a few seconds of no movement and reappears on the next
/// move.
#[tauri::command]
pub async fn set_video_cursor_autohide<R: Runtime>(
    _app: tauri::AppHandle<R>,
    enabled: bool,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        crate::playback::video_subclass::set_cursor_autohide(enabled);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = enabled;
    }
    Ok(())
}
