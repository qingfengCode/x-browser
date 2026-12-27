//! WebView2 hooks for tab webviews that Tauri/wry do not expose. Everything
//! here runs on the main thread — the apartment the WebView2 COM objects
//! belong to (see `set_zoom_inner`).

use super::*;

/// Attach the hooks to a freshly created tab webview:
///
/// - **navigation redirect tracking** — WebView2's `NavigationStarting` exposes
///   `IsRedirected`, which Tauri's URL-only callback drops; `native_nav_hook`
///   flips true only once this hook is live so the URL-only callback steps
///   aside (either handler order books a navigation exactly once, R-099);
/// - **zoom mirror** — the page zooms itself natively (Ctrl+wheel, pinch,
///   Ctrl + `=`/`-` in any frame, a site's remembered factor on navigation);
///   `ZoomFactorChanged` keeps the tab ledger, and so the percentage in the
///   address bar, in step with what is on screen;
/// - **downloads** — every download the page starts is handed to
///   [`super::downloads::download_starting`] instead of WebView2's own UI;
/// - **full screen** — a page putting an element full screen (a video's
///   button, `requestFullscreen`) takes the whole window:
///   [`super::session::note_page_fullscreen`].
///
/// Each hook stands on its own: one that fails to install is logged and
/// missed, and the others still go in. The tab itself must keep working —
/// zoom stays steerable from the address bar, a download without its hook
/// falls back to WebView2's own handling, a full-screen page simply stays
/// inside the content area.
#[cfg(windows)]
pub(super) fn attach(
    app: &AppHandle,
    wv: &Webview,
    tab_id: &str,
    native_nav_hook: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use webview2_com::{
        take_pwstr, ContainsFullScreenElementChangedEventHandler, DownloadStartingEventHandler,
        Microsoft::Web::WebView2::Win32::{ICoreWebView2, ICoreWebView2_4},
        NavigationStartingEventHandler, ZoomFactorChangedEventHandler,
    };
    use windows_core::Interface;

    let app = app.clone();
    let tab_id = tab_id.to_string();
    let failed_tab = tab_id.clone();
    // `with_webview` queues the closure onto the main thread.
    if let Err(e) = wv.with_webview(move |platform| {
        let controller = platform.controller();
        let core: ICoreWebView2 = match unsafe { controller.CoreWebView2() } {
            Ok(core) => core,
            Err(e) => {
                log::warn!("WebView2 hooks for tab {tab_id}: {e}");
                return;
            }
        };

        // R-099: read `IsRedirected` directly from WebView2. Runs on the main
        // thread inside the synchronous NavigationStarting dispatch, before
        // navigation commits. Works whether it runs before or after wry's own
        // NavigationStarting handler (checks `Cancel`, app-local and bridge
        // pseudo-URLs itself; sets `native_nav_hook` so wry's callback skips).
        let app_n = app.clone();
        let label_n = format!("tab-{tab_id}");
        let nav_hook_flag = native_nav_hook.clone();
        let nav_attached = unsafe {
            core.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut cancelled = windows_core::BOOL::default();
                    let cancel_known = args.Cancel(&mut cancelled).is_ok();
                    if cancel_known && cancelled.as_bool() {
                        return Ok(());
                    }
                    let uri = {
                        let mut p = windows_core::PWSTR::null();
                        args.Uri(&mut p)?;
                        take_pwstr(p)
                    };
                    if uri.starts_with("xbr-internal:") {
                        return Ok(());
                    }
                    let Ok(parsed) = url::Url::parse(&uri) else {
                        return Ok(());
                    };
                    if is_app_local_url_for_app(&app_n, &parsed) {
                        return Ok(());
                    }
                    let mut redirected = windows_core::BOOL::default();
                    let is_redirect = args
                        .IsRedirected(&mut redirected)
                        .map(|_| redirected.as_bool())
                        .unwrap_or(false);
                    if let Some(state) = app_n.try_state::<WebviewManager>() {
                        super::record_real_navigation_with_redirect(
                            &app_n,
                            &state,
                            &label_n,
                            &parsed,
                            is_redirect,
                        );
                    }
                    Ok(())
                })),
                &mut 0,
            )
        };
        match nav_attached {
            Ok(()) => nav_hook_flag.store(true, std::sync::atomic::Ordering::SeqCst),
            Err(e) => log::warn!("WebView2 navigation redirect hook for tab {tab_id}: {e}"),
        }

        let app_z = app.clone();
        let tab_z = tab_id.clone();
        let zoom = unsafe {
            controller.add_ZoomFactorChanged(
                &ZoomFactorChangedEventHandler::create(Box::new(move |sender, _| {
                    if let (Some(controller), Some(state)) =
                        (&sender, app_z.try_state::<WebviewManager>())
                    {
                        let mut factor = 0.0;
                        if controller.ZoomFactor(&mut factor).is_ok() {
                            super::session::note_engine_zoom(&app_z, &state, &tab_z, factor);
                        }
                    }
                    Ok(())
                })),
                &mut 0,
            )
        };
        if let Err(e) = zoom {
            log::warn!("zoom hook for tab {tab_id}: {e}");
        }

        let app_d = app.clone();
        let tab_d = tab_id.clone();
        let download = core.cast::<ICoreWebView2_4>().and_then(|core4| unsafe {
            core4.add_DownloadStarting(
                &DownloadStartingEventHandler::create(Box::new(move |_, args| {
                    super::downloads::download_starting(&app_d, &tab_d, args.as_ref())
                })),
                &mut 0,
            )
        });
        if let Err(e) = download {
            log::warn!("download hook for tab {tab_id}: {e}");
        }

        let app_f = app.clone();
        let tab_f = tab_id.clone();
        let fullscreen = unsafe {
            core.add_ContainsFullScreenElementChanged(
                &ContainsFullScreenElementChangedEventHandler::create(Box::new(
                    move |sender, _| {
                        if let (Some(core), Some(state)) =
                            (&sender, app_f.try_state::<WebviewManager>())
                        {
                            let mut contains = windows_core::BOOL::default();
                            if core.ContainsFullScreenElement(&mut contains).is_ok() {
                                super::session::note_page_fullscreen(
                                    &state,
                                    &app_f,
                                    &tab_f,
                                    contains.as_bool(),
                                );
                            }
                        }
                        Ok(())
                    },
                )),
                &mut 0,
            )
        };
        if let Err(e) = fullscreen {
            log::warn!("full-screen hook for tab {tab_id}: {e}");
        }
    }) {
        log::warn!("WebView2 hooks for tab {failed_tab} could not be installed: {e}");
    }
}

/// WebView2 only — see the Windows twin. Off Windows `native_nav_hook` stays
/// false and the Tauri URL-only callback keeps fallback bookkeeping.
#[cfg(not(windows))]
pub(super) fn attach(
    _app: &AppHandle,
    _wv: &Webview,
    _tab_id: &str,
    _native_nav_hook: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
}
