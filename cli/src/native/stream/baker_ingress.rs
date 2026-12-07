//! Namespace shared by the dedicated Baker ingress and ordinary transport guards.

const ROOT: &str = "/api/baker/chromiumq";

/// Reserve the entire namespace on ordinary transports, even if the method,
/// query or child path would be refused by the dedicated listener.
pub(super) fn is_reserved(target: &str) -> bool {
    let path = target.split(['?', '#']).next().unwrap_or(target);
    path.strip_prefix(ROOT)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

pub(super) const HTTP_REFUSED: &[u8] =
    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

#[cfg(test)]
mod tests {
    use super::is_reserved;

    #[test]
    fn dedicated_baker_namespace_stays_off_the_ordinary_transport() {
        for target in [
            "/api/baker/chromiumq/sessions",
            "/api/baker/chromiumq/sessions/0123456789abcdef0123456789abcdef/view",
            "/api/baker/chromiumq/sessions/0123456789abcdef0123456789abcdef/input",
            "/api/baker/chromiumq/sessions/0123456789abcdef0123456789abcdef/stream",
            "/api/baker/chromiumq/sessions?unexpected=1",
            "/api/baker/chromiumq/unrecognized",
        ] {
            assert!(is_reserved(target), "escaped dedicated namespace: {target}");
        }
        for target in [
            "/api/service/sessions",
            "/api/stream/4848",
            "/api/baker/chromiumq-other/sessions",
        ] {
            assert!(!is_reserved(target), "ordinary path changed: {target}");
        }
    }
}
