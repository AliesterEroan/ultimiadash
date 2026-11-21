#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Native window for the Ultimiadash. The Axum API/SSE server runs
//! in-process on 127.0.0.1:DASH_PORT and the webview loads it, so the URL is
//! never shown. A second launch focuses the existing window instead of
//! opening another (single-instance), which keeps the launcher button
//! idempotent.

use tauri::Manager;

fn main() {
    let (cfg, port) = ultimiadash::parse_config();
    let url = format!("http://127.0.0.1:{port}/");
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.unminimize();
                let _ = win.show();
                let _ = win.set_focus();
                // A bare ShowWindow(SW_RESTORE) restores the frame but can leave
                // the WebView2 content black after a minimize; the authentic
                // SC_RESTORE command goes through the webview host and resumes
                // painting. SetForegroundWindow then raises it over other apps.
                #[cfg(windows)]
                if let Ok(hwnd) = win.hwnd() {
                    extern "system" {
                        fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
                        fn SetForegroundWindow(hwnd: isize) -> i32;
                    }
                    unsafe {
                        PostMessageW(hwnd.0 as isize, 0x0112 /* WM_SYSCOMMAND */, 0xF120 /* SC_RESTORE */, 0);
                        SetForegroundWindow(hwnd.0 as isize);
                    }
                }
            }
        }))
        .setup(move |app| {
            // Bind before the window exists so the page never loads against a
            // dead port. If another process already serves it (e.g. a headless
            // dashboard), load that server instead of failing.
            match std::net::TcpListener::bind(("127.0.0.1", port)) {
                Ok(listener) => {
                    listener.set_nonblocking(true)?;
                    std::thread::spawn(move || {
                        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
                        rt.block_on(async move {
                            let listener =
                                tokio::net::TcpListener::from_std(listener).expect("listener");
                            axum::serve(listener, ultimiadash::router(cfg))
                                .await
                                .expect("serve");
                        });
                    });
                }
                Err(e) => eprintln!("port {port} already served ({e}) — loading existing server"),
            }
            tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::External(url.parse()?))
                .title("ULTIMIADASH")
                .inner_size(1440.0, 900.0)
                .min_inner_size(900.0, 600.0)
                .build()?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running Ultimiadash");
}