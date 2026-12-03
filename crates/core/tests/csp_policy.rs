//! The desktop webview must run under a real CSP, without script unsafe-*.

fn csp() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../apps/desktop/src-tauri/tauri.conf.json");
    let conf: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    conf["app"]["security"]["csp"]
        .as_str()
        .expect("csp must be a string, not null")
        .to_owned()
}

fn directive(csp: &str, name: &str) -> Option<String> {
    csp.split(';')
        .map(str::trim)
        .find(|d| d.split_whitespace().next() == Some(name))
        .map(str::to_owned)
}

#[test]
fn csp_is_present_with_a_restrictive_default() {
    let csp = csp();
    assert!(directive(&csp, "default-src").unwrap().contains("'self'"));
    assert!(directive(&csp, "object-src").unwrap().contains("'none'"));
}

#[test]
fn csp_scripts_have_no_unsafe_directives() {
    let csp = csp();
    let script =
        directive(&csp, "script-src").unwrap_or_else(|| directive(&csp, "default-src").unwrap());
    assert!(!script.contains("unsafe-eval"), "{script}");
    assert!(!script.contains("unsafe-inline"), "{script}");
    assert!(!directive(&csp, "default-src").unwrap().contains("unsafe-"));
}

#[test]
fn csp_connect_src_is_limited_to_self_and_loopback() {
    let connect = directive(&csp(), "connect-src").unwrap();
    for token in connect.split_whitespace().skip(1) {
        assert!(
            token == "'self'"
                || token.starts_with("http://127.0.0.1:")
                || token.starts_with("ws://127.0.0.1:")
                || token.starts_with("http://localhost:")
                || token.starts_with("ws://localhost:")
                || token.starts_with("ipc:")
                || token.starts_with("http://ipc.localhost"),
            "unexpected connect-src source: {token}"
        );
    }
}
