//! Turning what someone types or pastes into the addresses to try.

/// Paths that name an operation rather than the API, cut back off a
/// pasted URL.
const OPERATIONS: &[&str] = &[
    // Whole paths first, then the operation alone, so `/v1` or `/api/v1`
    // before it stays part of the root.
    "/api/v0/models",
    "/api/chat",
    "/api/generate",
    "/api/tags",
    "/api/show",
    "/api/ps",
    "/props",
    "/chat/completions",
    "/completions",
    "/responses",
    "/messages",
    "/models",
];

/// Ports local model servers listen on, most common first: Ollama, LM
/// Studio, llama.cpp, vLLM and SGLang.
const LOCAL_PORTS: &[u16] = &[11434, 1234, 8080, 8000, 30000];

/// The API roots to try for `input`, best guess first. A root has a scheme
/// and no trailing slash or operation path; it may end in `/v1` or
/// `/api/v1` where the input did.
pub fn candidates(input: &str) -> Vec<String> {
    let input = input.trim().trim_end_matches('/');
    if input.is_empty() {
        return Vec::new();
    }
    let (scheme, rest) = match input.split_once("://") {
        Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
        None => (None, input),
    };
    let (authority, path) = match rest.find('/') {
        Some(at) => (&rest[..at], &rest[at..]),
        None => (rest, ""),
    };
    let mut path = path.to_owned();
    for operation in OPERATIONS {
        if let Some(stripped) = path.strip_suffix(operation) {
            path = stripped.to_owned();
            break;
        }
    }
    let path = path.trim_end_matches('/');
    let host = host_of(authority);
    let has_port = authority
        .rsplit_once(':')
        .is_some_and(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        && !authority.ends_with(']');
    let local = is_local_host(host);
    let scheme = scheme.unwrap_or_else(|| if local { "http".into() } else { "https".into() });
    if has_port || !local || scheme == "https" {
        return vec![format!("{scheme}://{authority}{path}")];
    }
    LOCAL_PORTS
        .iter()
        .map(|port| format!("{scheme}://{authority}:{port}{path}"))
        .collect()
}

fn host_of(authority: &str) -> &str {
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    authority.split(':').next().unwrap_or(authority)
}

/// The host of a root, without port.
pub fn host(root: &str) -> &str {
    let rest = root.split_once("://").map_or(root, |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or(rest);
    host_of(authority)
}

/// Loopback, a private or Tailscale address, a `.local` or `.ts.net` name,
/// or a bare machine name: somewhere a model server runs without TLS.
pub fn is_local_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".local") || host.ends_with(".ts.net") {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        let [a, b, ..] = ip.octets();
        return ip.is_loopback()
            || ip.is_private()
            || ip.is_link_local()
            // Tailscale's CGNAT range, 100.64.0.0/10.
            || (a == 100 && (64..128).contains(&b));
    }
    if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
        return ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00;
    }
    !host.contains('.')
}

/// The root without a trailing `/v1`, for paths such as `/api/tags`.
pub fn strip_v1(root: &str) -> &str {
    root.strip_suffix("/v1").unwrap_or(root)
}

/// The root with `/v1`, for OpenAI-compatible paths.
pub fn with_v1(root: &str) -> String {
    if root.ends_with("/v1") {
        root.to_owned()
    } else {
        format!("{root}/v1")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_operation_urls_are_cut_back_to_the_api() {
        assert_eq!(
            candidates("http://localhost:1234/v1/chat/completions"),
            ["http://localhost:1234/v1"]
        );
        assert_eq!(
            candidates("https://openrouter.ai/api/v1/chat/completions/"),
            ["https://openrouter.ai/api/v1"]
        );
        assert_eq!(
            candidates("http://gpu-box:11434/api/tags"),
            ["http://gpu-box:11434"]
        );
        assert_eq!(
            candidates("api.openai.com/v1"),
            ["https://api.openai.com/v1"]
        );
    }

    #[test]
    fn local_addresses_without_a_port_try_the_usual_ports() {
        let tried = candidates("100.101.7.3");
        assert_eq!(tried[0], "http://100.101.7.3:11434");
        assert!(tried.contains(&"http://100.101.7.3:1234".to_owned()));
        assert_eq!(
            candidates("gpu-box.tail1234.ts.net")[0],
            "http://gpu-box.tail1234.ts.net:11434"
        );
        assert_eq!(
            candidates("192.168.1.20:8000"),
            ["http://192.168.1.20:8000"]
        );
        assert_eq!(candidates("  "), Vec::<String>::new());
    }

    #[test]
    fn hosts_are_classified() {
        assert!(is_local_host("127.0.0.1"));
        assert!(is_local_host("100.101.7.3"));
        assert!(is_local_host("10.0.0.5"));
        assert!(is_local_host("studio"));
        assert!(!is_local_host("100.200.1.1"));
        assert!(!is_local_host("api.openai.com"));
        assert_eq!(host("http://[::1]:11434/v1"), "::1");
        assert_eq!(host("https://openrouter.ai/api/v1"), "openrouter.ai");
        assert_eq!(strip_v1("http://h:1/v1"), "http://h:1");
        assert_eq!(with_v1("http://h:1"), "http://h:1/v1");
    }
}
