use crate::policy::{Frame, Route, WorkspaceAddress};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use tauri::webview::WebviewWindow;
use url::Url;

unsafe extern "C" {
    fn mm_workspace_install(webview: *mut c_void, context: *mut c_void, address: *const c_char);
}

pub fn install(window: &WebviewWindow, address: WorkspaceAddress) -> tauri::Result<()> {
    window.with_webview(move |webview| {
        let initial_url = CString::new(address.url().as_str()).expect("URL has no NUL bytes");
        let context = Box::into_raw(Box::new(address)).cast();
        // Tauri dispatches the closure to the main thread. The delegate owns context.
        unsafe { mm_workspace_install(webview.inner(), context, initial_url.as_ptr()) };
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn mm_workspace_route(
    context: *const WorkspaceAddress,
    url: *const c_char,
    frame: c_int,
    user_link: bool,
) -> c_int {
    if context.is_null() || url.is_null() {
        return Route::Deny as c_int;
    }
    let frame = match frame {
        0 => Frame::Main,
        1 => Frame::Child,
        2 => Frame::New,
        _ => return Route::Deny as c_int,
    };
    // Both pointers stay valid for this synchronous call from the WebKit delegate.
    let address = unsafe { &*context };
    let raw = unsafe { CStr::from_ptr(url) };
    let Some(url) = raw.to_str().ok().and_then(|text| Url::parse(text).ok()) else {
        return Route::Deny as c_int;
    };
    address.route(&url, frame, user_link) as c_int
}

#[unsafe(no_mangle)]
unsafe extern "C" fn mm_workspace_drop(context: *mut WorkspaceAddress) {
    // The delegate calls this once, during its deallocation.
    drop(unsafe { Box::from_raw(context) });
}
