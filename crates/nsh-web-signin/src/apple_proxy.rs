//! Dynamic macOS 14+ / iOS 17+ `WKWebsiteDataStore.proxyConfigurations` helper.
//!
//! Uses runtime `libc::dlsym` for Apple's `libnetwork.dylib` (`nw_proxy_config_*`)
//! and `respondsToSelector:` so older OS versions and SDKs continue to compile and
//! run cleanly without hard link-time dependencies.

use std::ffi::{CString, c_char, c_void};

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{msg_send, sel};

type NwEndpointCreateHost = unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_void;
type NwProxyConfigCreateHttpConnect =
    unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
type NwProxyConfigCreateSocksV5 = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type NwTlsCreateOptions = unsafe extern "C" fn() -> *mut c_void;
type NwProxyConfigSetAuth = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char);
type NwRelease = unsafe extern "C" fn(*mut c_void);

struct NetworkProxyFns {
    endpoint_create_host: NwEndpointCreateHost,
    create_http_connect: NwProxyConfigCreateHttpConnect,
    create_socksv5: NwProxyConfigCreateSocksV5,
    tls_create_options: Option<NwTlsCreateOptions>,
    set_auth: Option<NwProxyConfigSetAuth>,
    release: NwRelease,
}

unsafe fn load_sym<T>(handle: *mut c_void, name: &std::ffi::CStr) -> Option<T> {
    let mut ptr = if handle.is_null() {
        std::ptr::null_mut()
    } else {
        unsafe { libc::dlsym(handle, name.as_ptr()) }
    };
    if ptr.is_null() {
        ptr = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    }
    if ptr.is_null() {
        return None;
    }
    Some(unsafe { std::mem::transmute_copy(&ptr) })
}

fn load_network_fns() -> Option<NetworkProxyFns> {
    unsafe {
        let handle = libc::dlopen(c"/usr/lib/libnetwork.dylib".as_ptr(), libc::RTLD_LAZY);
        Some(NetworkProxyFns {
            endpoint_create_host: load_sym(handle, c"nw_endpoint_create_host")?,
            create_http_connect: load_sym(handle, c"nw_proxy_config_create_http_connect")?,
            create_socksv5: load_sym(handle, c"nw_proxy_config_create_socksv5")?,
            tls_create_options: load_sym(handle, c"nw_tls_create_options"),
            set_auth: load_sym(handle, c"nw_proxy_config_set_username_and_password"),
            release: load_sym(handle, c"nw_release")?,
        })
    }
}

fn percent_decode(raw: &str) -> String {
    url::form_urlencoded::parse(format!("v={raw}").as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| raw.to_owned())
}

/// Applies an optional per-plugin proxy URL to a `WKWebsiteDataStore` on macOS 14+ / iOS 17+.
pub(crate) fn apply_data_store_proxy(
    data_store: &AnyObject,
    proxy: Option<&str>,
    incognito: bool,
) {
    let supports: Bool = unsafe {
        msg_send![data_store, respondsToSelector: sel!(setProxyConfigurations:)]
    };
    if !supports.as_bool() {
        if proxy.is_some() {
            log::warn!(
                target: "nsh_web_signin",
                "WKWebsiteDataStore.setProxyConfigurations: unavailable on this OS version"
            );
        }
        return;
    }

    let clear_proxies = || {
        if let Some(arr_cls) = AnyClass::get(c"NSArray") {
            let empty: Option<Retained<AnyObject>> = unsafe { msg_send![arr_cls, array] };
            if let Some(arr) = empty {
                unsafe {
                    let _: () = msg_send![data_store, setProxyConfigurations: &*arr];
                }
            }
        }
    };

    let Some(raw) = proxy.map(str::trim).filter(|s| !s.is_empty()) else {
        if !incognito {
            clear_proxies();
        }
        return;
    };

    if raw.eq_ignore_ascii_case("direct://") {
        clear_proxies();
        return;
    }

    let Ok(parsed) = url::Url::parse(raw) else {
        log::warn!(target: "nsh_web_signin", "invalid WebView proxy URL");
        return;
    };
    let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) else {
        return;
    };
    let host_clean = host.trim_matches(|c| c == '[' || c == ']');
    let scheme = parsed.scheme().to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "https" => 443,
        "socks5" | "socks5h" => 1080,
        _ => 80,
    };
    let port = parsed.port().unwrap_or(default_port);

    let Some(fns) = load_network_fns() else {
        log::warn!(
            target: "nsh_web_signin",
            "libnetwork nw_proxy_config_* symbols unavailable"
        );
        return;
    };

    let (Ok(host_c), Ok(port_c)) = (CString::new(host_clean), CString::new(port.to_string()))
    else {
        return;
    };

    unsafe {
        let endpoint = (fns.endpoint_create_host)(host_c.as_ptr(), port_c.as_ptr());
        if endpoint.is_null() {
            return;
        }
        let cfg = match scheme.as_str() {
            "http" => (fns.create_http_connect)(endpoint, std::ptr::null_mut()),
            "https" => {
                let tls = fns
                    .tls_create_options
                    .map(|f| f())
                    .unwrap_or(std::ptr::null_mut());
                let c = (fns.create_http_connect)(endpoint, tls);
                if !tls.is_null() {
                    (fns.release)(tls);
                }
                c
            }
            "socks5" | "socks5h" => (fns.create_socksv5)(endpoint),
            _ => std::ptr::null_mut(),
        };
        if !cfg.is_null() {
            if !parsed.username().is_empty()
                && let Some(set_auth) = fns.set_auth
            {
                let user = percent_decode(parsed.username());
                let pass = parsed.password().map(percent_decode).unwrap_or_default();
                if let (Ok(u_c), Ok(p_c)) = (CString::new(user), CString::new(pass)) {
                    set_auth(cfg, u_c.as_ptr(), p_c.as_ptr());
                }
            }
            if let Some(arr_cls) = AnyClass::get(c"NSArray") {
                let arr: Option<Retained<AnyObject>> =
                    msg_send![arr_cls, arrayWithObject: cfg as *const AnyObject];
                if let Some(arr) = arr {
                    let _: () = msg_send![data_store, setProxyConfigurations: &*arr];
                }
            }
            (fns.release)(cfg);
        }
        (fns.release)(endpoint);
    }
}
