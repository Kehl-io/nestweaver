//! SSRF prevention for repo URLs — shared by the admin add-repo gate and the
//! clone/fetch-time guard.
//!
//! Two layers live here:
//! - **Synchronous, pure checks** ([`validate_repo_url`]) — scheme allowlist plus
//!   literal/alternate-encoded/IPv6-embedded internal-IP detection. No I/O.
//! - **Resolve-time enforcement** ([`guard_git_url`]) — resolves the host, rejects
//!   if any address is internal, and (for http/https) pins the validated public IP
//!   via `git -c http.curloptResolve=…` so git can't re-resolve to an internal
//!   target between our check and its connect (DNS-rebinding defense).
//!
//! The engine already depends on `url` + `std::net`; no extra dependency.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// True if a V4 address is an internal/non-routable target we must never reach:
/// loopback, RFC1918 private, link-local, CGNAT/RFC 6598 `100.64.0.0/10`, the
/// "this network" block `0.0.0.0/8` (which routes to loopback on some
/// platforms), the IETF protocol block `192.0.0.0/24` (includes the Oracle
/// Cloud legacy metadata address `192.0.0.192`), benchmarking `198.18.0.0/15`,
/// documentation ranges, multicast `224.0.0.0/4`, reserved `240.0.0.0/4`
/// (includes broadcast), and the Azure WireServer `168.63.129.16` (nw-877).
pub fn v4_is_internal(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_documentation()
        || v4.is_multicast()
        // 0.0.0.0/8 "this network"
        || octets[0] == 0
        // 240.0.0.0/4 reserved (incl. 255.255.255.255)
        || octets[0] >= 240
        // CGNAT / Shared Address Space (RFC 6598): 100.64.0.0/10
        || (octets[0] == 100 && (64..=127).contains(&octets[1]))
        // IETF protocol assignments 192.0.0.0/24 (Oracle IMDS legacy 192.0.0.192)
        || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        // Benchmarking 198.18.0.0/15
        || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
        // Azure WireServer / platform endpoint
        || v4 == Ipv4Addr::new(168, 63, 129, 16)
}

/// Extract an embedded IPv4 from the IPv6 transition forms that can smuggle an
/// internal V4 target past a naive IPv6-only check:
/// - NAT64 well-known prefix `64:ff9b::/96` (embedded V4 in the low 32 bits)
/// - 6to4 `2002:V4::/16` (embedded V4 in segments 1..3)
/// - IPv4-compatible `::a.b.c.d` (low 32 bits when the high 96 bits are zero and
///   it is not the IPv4-mapped `::ffff:a.b.c.d` form, which is handled separately)
pub fn embedded_ipv4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let seg = v6.segments();
    let v4_from =
        |hi: u16, lo: u16| Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8);
    // NAT64 64:ff9b::/96 — IPv4 in the low 32 bits.
    if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2..6] == [0, 0, 0, 0] {
        return Some(v4_from(seg[6], seg[7]));
    }
    // 6to4 2002:V4::/16 — IPv4 in segments 1..3.
    if seg[0] == 0x2002 {
        return Some(v4_from(seg[1], seg[2]));
    }
    // IPv4-compatible ::a.b.c.d — high 96 bits zero (excludes ::ffff:a.b.c.d,
    // whose segment 5 is 0xffff), and not the all-zero unspecified address.
    if seg[0..6] == [0, 0, 0, 0, 0, 0] && (seg[6] != 0 || seg[7] != 0) {
        return Some(v4_from(seg[6], seg[7]));
    }
    None
}

/// True if `ip` is an internal/private target SSRF must never reach. Handles
/// raw V4/V6, IPv4-mapped (`::ffff:a.b.c.d`), and the IPv6 transition forms
/// (NAT64 / 6to4 / v4-compatible) that can embed an internal V4. Pure — no I/O.
pub fn ip_is_internal(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4_is_internal(v4),
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() {
                return true;
            }
            // IPv4-mapped (::ffff:a.b.c.d) hiding an internal V4 target.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4_is_internal(v4);
            }
            // Unique-local fc00::/7 (is_unique_local is nightly-only).
            if (v6.segments()[0] & 0xfe00) == 0xfc00 {
                return true;
            }
            // Link-local fe80::/10 (is_unicast_link_local is nightly-only).
            if (v6.segments()[0] & 0xffc0) == 0xfe80 {
                return true;
            }
            // Deprecated site-local fec0::/10 (nw-877).
            if (v6.segments()[0] & 0xffc0) == 0xfec0 {
                return true;
            }
            // Multicast ff00::/8 (nw-877).
            if (v6.segments()[0] & 0xff00) == 0xff00 {
                return true;
            }
            // Documentation 2001:db8::/32 (nw-877).
            if v6.segments()[0] == 0x2001 && v6.segments()[1] == 0x0db8 {
                return true;
            }
            // Local-use NAT64 64:ff9b:1::/48 (RFC 8215; not the well-known
            // /96 handled by `embedded_ipv4`) (nw-877).
            if v6.segments()[0] == 0x0064 && v6.segments()[1] == 0xff9b && v6.segments()[2] == 1 {
                return true;
            }
            // NAT64 / 6to4 / v4-compatible embedding an internal V4 target.
            embedded_ipv4(v6).is_some_and(v4_is_internal)
        }
    }
}

/// Parse one IPv4 "part" using the inet_aton number grammar that alternate-
/// encoding SSRF payloads abuse: hex (`0x`/`0X` prefix), octal (leading `0`),
/// or decimal. Returns the numeric value, which the caller range-checks.
pub fn parse_ipv4_part(part: &str) -> Option<u64> {
    if part.is_empty() {
        return None;
    }
    let (radix, digits) =
        if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            (16, hex)
        } else if part.len() > 1 && part.starts_with('0') {
            (8, &part[1..])
        } else {
            (10, part)
        };
    if digits.is_empty() {
        return None;
    }
    u64::from_str_radix(digits, radix).ok()
}

/// Parse an alternate-encoded IPv4 host into an `Ipv4Addr`. Covers the inet_aton
/// forms that `url::Url` leaves as opaque domain strings for non-special schemes
/// (git/ssh): single decimal (`2130706433`), hex (`0x7f000001`), octal
/// (`017700000001`), and 2–4 dotted parts in any of those bases. Returns `None`
/// for anything that isn't a fully-numeric host (e.g. a real DNS name).
pub fn parse_numeric_ipv4(host: &str) -> Option<Ipv4Addr> {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let nums: Vec<u64> = parts
        .iter()
        .map(|p| parse_ipv4_part(p))
        .collect::<Option<Vec<_>>>()?;
    let addr: u32 = match nums.as_slice() {
        // a — the whole 32-bit address.
        [a] => u32::try_from(*a).ok()?,
        // a.b — a is the top octet, b the low 24 bits.
        [a, b] => {
            if *a > 0xff || *b > 0x00ff_ffff {
                return None;
            }
            ((*a as u32) << 24) | (*b as u32)
        }
        // a.b.c — a, b are octets, c the low 16 bits.
        [a, b, c] => {
            if *a > 0xff || *b > 0xff || *c > 0xffff {
                return None;
            }
            ((*a as u32) << 24) | ((*b as u32) << 16) | (*c as u32)
        }
        // a.b.c.d — standard dotted quad.
        [a, b, c, d] => {
            if [a, b, c, d].iter().any(|n| **n > 0xff) {
                return None;
            }
            ((*a as u32) << 24) | ((*b as u32) << 16) | ((*c as u32) << 8) | (*d as u32)
        }
        _ => return None,
    };
    Some(Ipv4Addr::from(addr))
}

/// Parse a URL host string into an `IpAddr` if it denotes a literal address —
/// including bracketed IPv6 (`[::1]`) and the alternate IPv4 encodings
/// (decimal/hex/octal) that bypass `url::Url`'s IP detection on non-special
/// schemes. Returns `None` for genuine DNS hostnames. Pure — no DNS lookup.
pub fn parse_host_as_ip(host: &str) -> Option<IpAddr> {
    // `host_str()` brackets IPv6 literals (e.g. `[::1]`); strip them so the
    // address parses.
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);

    // Standard dotted-decimal IPv4 or an IPv6 literal.
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some(ip);
    }

    // Alternate IPv4 encodings left as opaque domain strings by `url::Url`.
    parse_numeric_ipv4(host).map(IpAddr::V4)
}

/// True if ANY resolved address is internal. Split out from the DNS lookup so it
/// can be unit-tested with synthetic address lists (no live DNS). See
/// `resolve_host` for the blocking lookup that feeds this.
pub fn any_resolved_ip_is_internal(addrs: &[IpAddr]) -> bool {
    addrs.iter().copied().any(ip_is_internal)
}

/// Blocking DNS resolution of a hostname to every address it maps to, via the
/// system resolver (`std::net`). Returns an error on resolution failure so
/// callers fail closed — an unresolvable host is treated as potentially
/// internal rather than silently allowed through. MUST run on a blocking
/// thread (it blocks).
pub fn resolve_host(host: &str) -> Result<Vec<IpAddr>, String> {
    use std::net::ToSocketAddrs;
    match (host, 0u16).to_socket_addrs() {
        Ok(iter) => Ok(iter.map(|sa| sa.ip()).collect()),
        Err(e) => {
            tracing::warn!("DNS resolution failed for host '{host}': {e}");
            Err(format!("DNS resolution failed for '{host}': {e}"))
        }
    }
}

/// Extract the DNS hostname from a repo URL that still needs resolve-time SSRF
/// validation — i.e. a host that is NOT a literal/encoded IP (those are checked
/// synchronously in `validate_repo_url`). Returns `None` for IP literals or URLs
/// without a host.
pub fn host_to_resolve(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    if parse_host_as_ip(host).is_some() {
        return None;
    }
    Some(host.to_string())
}

/// Validate a repo URL's scheme and host to prevent SSRF.
///
/// Rejects unsupported schemes (only https/http/ssh are allowed) and any
/// host that resolves to an internal/private target — `localhost`, the cloud
/// metadata endpoint, and private/loopback/link-local/unique-local IP ranges
/// (OWASP SSRF Prevention Cheat Sheet). Literal, alternate-encoded
/// (decimal/hex/octal), and IPv6-embedded IPv4 forms are all covered here
/// synchronously; DNS hostnames are additionally resolve-checked at add-time
/// (see `add_repo`) and at clone/fetch-time (see [`guard_git_url`]). The
/// returned `Err` is the user-facing message.
pub fn validate_repo_url(url: &str) -> Result<(), String> {
    // A legitimate git remote URL never contains raw whitespace or control
    // characters. Reject them at the boundary so a malformed URL (e.g. one with
    // an embedded shell fragment like `.../y; rm -rf /`) can't be accepted and
    // persisted into the config as a permanently-failing repo. Defense-in-depth
    // only: the clone runs via argv with a `--` separator (no shell), so such a
    // URL is inert regardless — this just keeps garbage out of the config.
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "invalid URL '{url}': contains whitespace or control characters"
        ));
    }

    // nw-876: the guard validates the host the `url` crate (WHATWG rules, where
    // `\` is a `/`) extracts, but git hands the SAME raw string to libcurl,
    // which treats `\` as ordinary userinfo. `http://github.com\@127.0.0.1/x`
    // therefore validates as `github.com` while git dials `127.0.0.1`. No
    // legitimate remote URL contains a backslash (or its percent-encoding), so
    // reject them outright: the string git receives is then parsed identically
    // by both parsers. (We reject rather than re-serialize so every caller that
    // passes the original string on to git stays correct without changes.)
    if url.contains('\\') || url.to_ascii_lowercase().contains("%5c") {
        return Err(format!(
            "invalid URL '{url}': backslashes (or %5c) are not allowed"
        ));
    }

    // Validate URL scheme to prevent SSRF via file:// or other unexpected schemes.
    let allowed_schemes = ["https", "http", "ssh"];
    let parsed = match url::Url::parse(url) {
        Ok(p) if allowed_schemes.contains(&p.scheme()) => p,
        Ok(parsed) => {
            return Err(format!(
                "unsupported URL scheme '{}': allowed schemes are {}",
                parsed.scheme(),
                allowed_schemes.join(", ")
            ));
        }
        Err(e) => {
            return Err(format!("invalid URL '{url}': {e}"));
        }
    };

    // A network remote needs a host. `ssh:foo` parses with no host, but git
    // reads it as scp-form `ssh:foo` (host "ssh"): the guard would validate
    // nothing while git dials something.
    if parsed.host_str().is_none() {
        return Err(format!("invalid URL '{url}': missing host"));
    }
    // More than one `@` in the authority is a userinfo/host ambiguity no
    // legitimate remote needs (nw-876 hardening).
    if let Some(rest) = url.split_once("://").map(|(_, r)| r) {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.matches('@').count() > 1 {
            return Err(format!(
                "invalid URL '{url}': ambiguous userinfo (multiple '@' in authority)"
            ));
        }
    }

    // SSRF prevention: reject internal/private targets (OWASP SSRF Prevention
    // Cheat Sheet). `parse_host_as_ip` also catches alternate IPv4 encodings
    // (decimal/hex/octal) that `url::Url` leaves as opaque domain strings, and
    // `ip_is_internal` unwraps IPv6-embedded IPv4 (mapped/NAT64/6to4/compatible).
    if let Some(host) = parsed.host_str() {
        if host == "localhost" || host == "metadata.google.internal" {
            return Err(format!(
                "rejected hostname '{host}': internal addresses not allowed"
            ));
        }
        if let Some(ip) = parse_host_as_ip(host)
            && ip_is_internal(ip)
        {
            return Err(format!(
                "rejected IP '{ip}': private/loopback addresses not allowed"
            ));
        }
    }

    Ok(())
}

/// Whether a config-declared repo URL is safe to enqueue during a reload.
///
/// Applies the same synchronous SSRF checks as `add_repo` (`validate_repo_url`)
/// so repos loaded from `instance.toml` can't smuggle in an internal/private
/// target that the add-repo API would reject. DNS resolution is intentionally
/// not performed here — config reload must stay non-blocking — so only the
/// synchronous checks (scheme, literal/encoded internal IPs, localhost/metadata
/// hostnames) apply; that matches add_repo's pre-resolution gate. The
/// clone/fetch-time [`guard_git_url`] performs the resolve-time enforcement.
pub fn config_repo_url_allowed(url: &str) -> bool {
    validate_repo_url(url).is_ok()
}

// ── Clone/fetch-time guard ──────────────────────────────────────────────────

/// Error returned by [`guard_git_url`] when a URL must not be cloned/fetched.
#[derive(Debug, Clone)]
pub enum SsrfError {
    /// The URL could not be parsed.
    InvalidUrl(String),
    /// The scheme is not one we allow over the network (git:// and friends).
    UnsupportedScheme(String),
    /// A synchronous [`validate_repo_url`] check rejected the URL.
    Rejected(String),
    /// The host resolved (or is a literal) to an internal/private address.
    ResolvesInternal(String),
    /// DNS could not answer. Kept distinct from a successful resolution to a
    /// forbidden address so per-host breakers can count actual DNS outages.
    ResolutionFailed(String),
}

impl std::fmt::Display for SsrfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SsrfError::InvalidUrl(m) => write!(f, "invalid repo URL: {m}"),
            SsrfError::UnsupportedScheme(s) => write!(
                f,
                "unsupported URL scheme '{s}': only https/http/ssh remotes may be cloned"
            ),
            SsrfError::Rejected(m) => write!(f, "{m}"),
            SsrfError::ResolutionFailed(h) => {
                write!(f, "rejected host '{h}': DNS resolution failed")
            }
            SsrfError::ResolvesInternal(h) => write!(
                f,
                "rejected host '{h}': resolves to an internal/private address"
            ),
        }
    }
}

impl std::error::Error for SsrfError {}

/// The git config args a guarded clone/fetch must prepend (`-c key=val` pairs).
///
/// For http/https these pin the validated public IP via libcurl's `--resolve`
/// equivalent and disable redirects; for ssh and file:// it is empty.
#[derive(Debug, Clone, Default)]
pub struct GitNetGuard {
    /// Args to prepend before the git subcommand (e.g. `["-c", "http.curloptResolve=…"]`).
    pub config_args: Vec<String>,
    /// Fully frozen direct OpenSSH command for a validated SSH origin.
    pub ssh_command: Option<String>,
}

/// Quote one argument for Git's shell-parsed GIT_SSH_COMMAND.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Evaluate operator SSH configuration once and freeze its effective options.
/// The actual connection never rereads that configuration: all effective
/// options are supplied on the command line with `-F /dev/null`.
fn pinned_ssh_command(parsed: &url::Url, host: &str, ip: IpAddr) -> Result<String, SsrfError> {
    if std::env::var_os("GIT_SSH").is_some() || std::env::var_os("GIT_SSH_COMMAND").is_some() {
        return Err(SsrfError::Rejected(
            "guarded SSH does not support GIT_SSH or GIT_SSH_COMMAND wrappers".into(),
        ));
    }
    let ssh = "/usr/bin/ssh";
    let mut query = std::process::Command::new(ssh);
    query.arg("-G");
    if !parsed.username().is_empty() {
        query.arg("-l").arg(parsed.username());
    }
    if let Some(port) = parsed.port() {
        query.arg("-p").arg(port.to_string());
    }
    query.arg("--").arg(host);
    let config = evaluate_ssh_config(query)?;
    freeze_ssh_config(&config, host, ip)
}

fn evaluate_ssh_config(mut query: std::process::Command) -> Result<String, SsrfError> {
    // OpenSSH uses $SHELL for Match exec even in configuration-query mode.
    // A nonexecutable shell makes a matching exec directive fail before it
    // starts any command. The actual connection uses no configuration files.
    query.env("SHELL", "/dev/null").env("LC_ALL", "C");
    let output = crate::git_cmd::run_git_with_timeout_and_output_limit(
        query,
        std::time::Duration::from_secs(10),
        64 * 1024,
    )
    .map_err(|_| {
        SsrfError::Rejected("guarded SSH requires responsive direct OpenSSH at /usr/bin/ssh".into())
    })?;
    if !output.status.success() {
        if String::from_utf8_lossy(&output.stderr).contains("Shell \"/dev/null\" is not executable")
        {
            return Err(SsrfError::Rejected(
                "guarded SSH does not support Match exec".into(),
            ));
        }
        return Err(SsrfError::Rejected(
            "could not evaluate OpenSSH configuration for guarded SSH".into(),
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|_| SsrfError::Rejected("OpenSSH configuration is not UTF-8".into()))
}

fn freeze_ssh_config(config: &str, host: &str, ip: IpAddr) -> Result<String, SsrfError> {
    let ssh = "/usr/bin/ssh";
    let mut options = Vec::new();
    let mut port = None;
    let mut alias = None;
    for line in config.lines() {
        let (key, value) = line.split_once(' ').ok_or_else(|| {
            SsrfError::Rejected("unsupported OpenSSH configuration output".into())
        })?;
        if value.contains('\r') || value.contains('\n') || value.contains('\0') {
            return Err(SsrfError::Rejected(
                "unsupported OpenSSH configuration value".into(),
            ));
        }
        if matches!(
            key,
            "identityfile"
                | "certificatefile"
                | "identityagent"
                | "userknownhostsfile"
                | "globalknownhostsfile"
        ) && (value.contains('\\')
            || value.contains('"')
            || value.contains('\'')
            || value.contains('%')
            || (matches!(key, "identityfile" | "certificatefile" | "identityagent")
                && value.contains(char::is_whitespace))
            || (matches!(key, "userknownhostsfile" | "globalknownhostsfile")
                && value
                    .split_whitespace()
                    .any(|p| !(p.starts_with('/') || p.starts_with("~/") || p == "none"))))
        {
            return Err(SsrfError::Rejected(format!(
                "guarded SSH cannot safely freeze {key}"
            )));
        }
        match key {
            "include" | "match" | "localcommand" | "setenv" | "localforward" | "remoteforward"
            | "dynamicforward" => {
                return Err(SsrfError::Rejected(format!(
                    "guarded SSH does not support dynamic {key}"
                )));
            }
            "permitlocalcommand" if !matches!(value, "no" | "false") => {
                return Err(SsrfError::Rejected(
                    "guarded SSH does not support PermitLocalCommand".into(),
                ));
            }
            "forwardagent" | "forwardx11" | "tunnel" if !matches!(value, "no" | "false") => {
                return Err(SsrfError::Rejected(format!(
                    "guarded SSH does not support effective {key}"
                )));
            }
            "controlpath" if !value.eq_ignore_ascii_case("none") => {
                return Err(SsrfError::Rejected(
                    "guarded SSH does not support ControlPath multiplexing".into(),
                ));
            }
            "proxycommand" | "proxyjump" if !value.eq_ignore_ascii_case("none") => {
                return Err(SsrfError::Rejected(format!(
                    "guarded SSH does not support effective {key}"
                )));
            }
            "hostname" if !value.eq_ignore_ascii_case(host) => {
                return Err(SsrfError::Rejected(
                    "guarded SSH does not support a HostName rewrite".into(),
                ));
            }
            "stricthostkeychecking" if matches!(value, "no" | "off" | "false") => {
                return Err(SsrfError::Rejected(
                    "guarded SSH requires host-key checking".into(),
                ));
            }
            "knownhostscommand" if !value.eq_ignore_ascii_case("none") => {
                return Err(SsrfError::Rejected(
                    "guarded SSH does not support KnownHostsCommand".into(),
                ));
            }
            "port" => port = value.parse::<u16>().ok(),
            "hostkeyalias" if !value.eq_ignore_ascii_case("none") => alias = Some(value.to_owned()),
            _ => {}
        }
        if !matches!(
            key,
            "host"
                | "hostname"
                | "hostkeyalias"
                | "proxycommand"
                | "proxyjump"
                | "controlmaster"
                | "controlpath"
                | "canonicalizehostname"
        ) {
            options.push(format!("{key}={value}"));
        }
    }
    let port =
        port.ok_or_else(|| SsrfError::Rejected("OpenSSH did not report an effective port".into()))?;
    let expected_alias = if port == 22 {
        host.to_owned()
    } else {
        format!("[{host}]:{port}")
    };
    if alias
        .as_ref()
        .is_some_and(|a| !a.eq_ignore_ascii_case(&expected_alias))
    {
        return Err(SsrfError::Rejected(
            "guarded SSH does not support a different HostKeyAlias".into(),
        ));
    }
    let alias = expected_alias;
    let mut args = vec![ssh.to_owned(), "-F".into(), "/dev/null".into()];
    for opt in [
        format!("HostName={ip}"),
        format!("HostKeyAlias={alias}"),
        "ProxyCommand=none".into(),
        "ProxyJump=none".into(),
        "ControlMaster=no".into(),
        "ControlPath=none".into(),
        "ClearAllForwardings=yes".into(),
        "CanonicalizeHostname=no".into(),
    ]
    .into_iter()
    .chain(options)
    {
        args.push("-o".into());
        args.push(opt);
    }
    Ok(args
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" "))
}

/// Build the `git -c http.curloptResolve=…` value that pins `host:port` to a
/// specific connect IP (libcurl `--resolve` equivalent). git connects to exactly
/// this IP and skips its own DNS; TLS SNI/cert validation still use `host`.
/// IPv6 addresses are bracketed per the curl resolve-host grammar.
pub fn resolve_config_arg(host: &str, port: u16, ip: IpAddr) -> String {
    let ip_str = match ip {
        IpAddr::V6(v6) => format!("[{v6}]"),
        IpAddr::V4(v4) => v4.to_string(),
    };
    format!("http.curloptResolve={host}:{port}:{ip_str}")
}

/// Pick the address to pin from a resolved set, preferring IPv4 (its
/// curloptResolve form is unambiguous across git versions) and falling back to
/// the first address otherwise.
fn pick_pin_ip(addrs: &[IpAddr]) -> Option<IpAddr> {
    addrs
        .iter()
        .copied()
        .find(IpAddr::is_ipv4)
        .or_else(|| addrs.first().copied())
}

/// Validate a repo URL immediately before a git clone/fetch and return the git
/// config args to pin the connection (DNS-rebinding defense).
///
/// Behavior by scheme:
/// - `https`/`http` — runs [`validate_repo_url`], resolves the host, rejects if
///   any resolved address is internal, then pins the validated public IP via
///   `-c http.curloptResolve=host:port:ip` **and** `-c http.followRedirects=false`
///   (block redirect-based rebinding).
/// - `ssh` — freezes effective OpenSSH settings and pins a direct numeric address
///   while retaining the original host-key authority; proxy transports are rejected.
/// - `file://`, `git://`, and any other scheme — **rejected**. `file://` is a
///   local clone source (arbitrary-repo disclosure) and `git://` is
///   plaintext/un-pinnable; neither may be reached over the clone/fetch path.
///   This guard is the *last* line of defense — it must reject non-remote
///   schemes itself, not rely on the entry-point allowlist having run first.
///   (Hermetic tests that clone on-disk `file://` fixtures opt in via a
///   `cfg(test)`-only allowance in `bare_clone`, never in production.)
///
/// Fails **closed** on DNS resolution error: an unresolvable host is rejected
/// (treated as potentially internal), matching the add-time gate.
pub fn guard_git_url(url: &str) -> Result<GitNetGuard, SsrfError> {
    let parsed =
        url::Url::parse(url).map_err(|e| SsrfError::InvalidUrl(format!("'{url}': {e}")))?;
    let scheme = parsed.scheme();

    // Only schemes we can pin are allowed over the network.
    // file:// (local-repo disclosure) and git://
    // (plaintext, un-pinnable) are rejected here as the last line of defense.
    if !matches!(scheme, "https" | "http" | "ssh") {
        return Err(SsrfError::UnsupportedScheme(scheme.to_string()));
    }

    // Synchronous checks: scheme allowlist + literal/encoded/embedded internal IP.
    validate_repo_url(url).map_err(SsrfError::Rejected)?;

    let host = parsed
        .host_str()
        .ok_or_else(|| SsrfError::InvalidUrl(format!("'{url}': missing host")))?;

    // Resolve the host (literal IP → use it directly; DNS name → look it up) and
    // reject if anything it points at is internal. DNS failure = fail closed.
    let resolved: Vec<IpAddr> = match parse_host_as_ip(host) {
        Some(ip) => vec![ip],
        None => resolve_host(host).map_err(|_| SsrfError::ResolutionFailed(host.to_string()))?,
    };
    if any_resolved_ip_is_internal(&resolved) {
        return Err(SsrfError::ResolvesInternal(host.to_string()));
    }

    if scheme == "ssh" {
        let ssh_host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        let ip =
            pick_pin_ip(&resolved).ok_or_else(|| SsrfError::ResolutionFailed(host.to_owned()))?;
        return Ok(GitNetGuard {
            config_args: Vec::new(),
            ssh_command: Some(pinned_ssh_command(&parsed, ssh_host, ip)?),
        });
    }

    // http/https: pin the validated public IP and disable redirects.
    let port = parsed.port_or_known_default().unwrap_or(443);
    let mut config_args = Vec::new();
    if let Some(ip) = pick_pin_ip(&resolved) {
        config_args.push("-c".to_string());
        config_args.push(resolve_config_arg(host, port, ip));
    }
    config_args.push("-c".to_string());
    config_args.push("http.followRedirects=false".to_string());
    Ok(GitNetGuard {
        config_args,
        ssh_command: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_frozen_options_keep_direct_pin_and_host_authority_nw_892() {
        let host = "ssh.example.invalid";
        let output = std::process::Command::new("/usr/bin/ssh")
            .args(["-F", "/dev/null", "-G", "-p", "2222", "--", host])
            .output()
            .unwrap();
        assert!(output.status.success());
        let config = std::str::from_utf8(&output.stdout).unwrap();
        let command = freeze_ssh_config(config, host, "192.0.2.10".parse().unwrap()).unwrap();
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("{command} -G -- {host}"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let frozen = String::from_utf8(output.stdout).unwrap();
        assert!(frozen.lines().any(|line| line == "hostname 192.0.2.10"));
        assert!(
            frozen
                .lines()
                .any(|line| line == "hostkeyalias [ssh.example.invalid]:2222")
        );
        assert!(frozen.lines().any(|line| line == "port 2222"));
        assert!(frozen.lines().any(|line| line == "controlmaster false"));
        assert!(
            !frozen
                .lines()
                .any(|line| line.starts_with("proxycommand ") || line.starts_with("proxyjump "))
        );
    }

    #[test]
    fn ssh_effective_config_refuses_match_exec_nw_892() {
        let config = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            config.path(),
            "Match exec \"/usr/bin/true\"\n    HostName rewritten.example.invalid\n",
        )
        .unwrap();
        let mut query = std::process::Command::new("/usr/bin/ssh");
        query
            .args(["-G", "-F"])
            .arg(config.path())
            .args(["--", "ssh.example.invalid"]);
        let error = evaluate_ssh_config(query).unwrap_err();
        assert!(error.to_string().contains("Match exec"), "{error}");
    }

    #[test]
    fn ssh_ipv6_host_key_authority_has_one_bracket_pair_nw_892() {
        let command = freeze_ssh_config(
            "port 2222\nhostname 2606:4700:4700::1111\n",
            "2606:4700:4700::1111",
            "2606:4700:4700::1111".parse().unwrap(),
        )
        .unwrap();
        assert!(command.contains("HostKeyAlias=[2606:4700:4700::1111]:2222"));
        assert!(!command.contains("HostKeyAlias=[["));
    }

    #[test]
    fn ssh_rejects_proxy_rewrite_and_ambiguous_known_hosts_nw_892() {
        for config in [
            "port 22\nproxycommand arbitrary\n",
            "port 22\nproxyjump elsewhere\n",
            "port 22\nhostname elsewhere\n",
            "port 22\nuserknownhostsfile /tmp/space name\n",
            "port 22\nstricthostkeychecking false\n",
            "port 22\nknownhostscommand arbitrary\n",
            "port 22\nhostkeyalias different\n",
            "port 22\ncontrolpath /tmp/control\n",
            "port 22\nlocalcommand arbitrary\n",
            "port 22\npermitlocalcommand yes\n",
            "port 22\ninclude /tmp/config\n",
        ] {
            assert!(freeze_ssh_config(config, "8.8.8.8", "8.8.8.8".parse().unwrap()).is_err());
        }
    }

    #[test]
    fn validate_repo_url_rejects_internal_targets() {
        // Bare IPv4 hosts, wrapped in an allowed scheme, must be rejected.
        for host in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "0.0.0.0",
            "100.64.0.1",      // CGNAT (RFC 6598)
            "100.127.255.254", // CGNAT upper bound
        ] {
            let url = format!("https://{host}/repo");
            assert!(
                validate_repo_url(&url).is_err(),
                "expected {url} to be rejected"
            );
        }

        // Bare IPv6 hosts (bracketed in URLs) must be rejected: loopback,
        // link-local, unique-local, and IPv4-mapped private.
        for host in ["::1", "fe80::1", "fd00::1", "fc00::1", "::ffff:192.168.1.1"] {
            let url = format!("https://[{host}]/repo");
            assert!(
                validate_repo_url(&url).is_err(),
                "expected {url} to be rejected"
            );
        }

        // Full URLs: unspecified IPv6, disallowed scheme, internal hostname.
        for url in ["http://[::]/", "file:///etc/passwd", "git://localhost/repo"] {
            assert!(
                validate_repo_url(url).is_err(),
                "expected {url} to be rejected"
            );
        }
    }

    #[test]
    fn validate_repo_url_accepts_public_https() {
        for url in [
            "https://github.com/acme/api.git",
            "https://gitlab.com/acme/widgets.git",
        ] {
            assert!(
                validate_repo_url(url).is_ok(),
                "expected {url} to be accepted, got {:?}",
                validate_repo_url(url)
            );
        }
    }

    #[test]
    fn validate_repo_url_rejects_whitespace_and_control_chars() {
        for url in [
            "https://github.com/x/y; rm -rf /", // embedded space
            "https://github.com/a b/c",         // space in path
            "https://github.com/x/y\n",         // trailing newline
            "https://github.com/x/y\ttab",      // tab
        ] {
            assert!(
                validate_repo_url(url).is_err(),
                "expected {url:?} to be rejected for whitespace/control chars"
            );
        }
        // A well-formed URL is still accepted.
        assert!(validate_repo_url("https://github.com/acme/api").is_ok());
    }

    #[test]
    fn parse_numeric_ipv4_decodes_alternate_encodings() {
        // Loopback in decimal / hex / octal — the classic SSRF bypasses.
        assert_eq!(
            parse_numeric_ipv4("2130706433"),
            Some(Ipv4Addr::new(127, 0, 0, 1))
        );
        assert_eq!(
            parse_numeric_ipv4("0x7f000001"),
            Some(Ipv4Addr::new(127, 0, 0, 1))
        );
        assert_eq!(
            parse_numeric_ipv4("017700000001"),
            Some(Ipv4Addr::new(127, 0, 0, 1))
        );
        // A public address in hex stays public.
        assert_eq!(
            parse_numeric_ipv4("0x08080808"),
            Some(Ipv4Addr::new(8, 8, 8, 8))
        );
        // Mixed-base dotted (inet_aton) forms.
        assert_eq!(
            parse_numeric_ipv4("0x7f.0.0.1"),
            Some(Ipv4Addr::new(127, 0, 0, 1))
        );
        assert_eq!(
            parse_numeric_ipv4("127.1"),
            Some(Ipv4Addr::new(127, 0, 0, 1))
        );
        // Genuine DNS names and out-of-range numbers are not IPs.
        assert_eq!(parse_numeric_ipv4("github.com"), None);
        assert_eq!(parse_numeric_ipv4("0x1_0000_0000"), None);
        assert_eq!(parse_numeric_ipv4("1.2.3.4.5"), None);
        assert_eq!(parse_numeric_ipv4("256.0.0.1"), None);
    }

    #[test]
    fn parse_host_as_ip_handles_literals_and_encodings() {
        // Alternate-encoded loopback resolves to an IpAddr we can range-check.
        for host in ["2130706433", "0x7f000001", "017700000001"] {
            assert_eq!(
                parse_host_as_ip(host),
                Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))),
                "host {host} should decode to 127.0.0.1"
            );
        }
        // Public hex encoding decodes to the real public address.
        assert_eq!(
            parse_host_as_ip("0x08080808"),
            Some(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
        );
        // Bracketed IPv6 literal (as `host_str()` returns it).
        assert_eq!(
            parse_host_as_ip("[::1]"),
            Some(IpAddr::V6(Ipv6Addr::LOCALHOST))
        );
        // Plain dotted quad.
        assert_eq!(
            parse_host_as_ip("10.0.0.1"),
            Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)))
        );
        // A real DNS name is not an IP literal.
        assert_eq!(parse_host_as_ip("github.com"), None);
    }

    #[test]
    fn ip_is_internal_flags_encoded_and_embedded_loopback() {
        // Alternate-encoded loopback (decimal/hex/octal) → internal.
        for host in ["2130706433", "0x7f000001", "017700000001"] {
            let ip = parse_host_as_ip(host).expect("decodes to an IP");
            assert!(ip_is_internal(ip), "{host} ({ip}) should be internal");
        }

        // IPv6 transition forms embedding an internal V4 → internal.
        for s in [
            "64:ff9b::7f00:1",    // NAT64 -> 127.0.0.1
            "2002:7f00:1::",      // 6to4 -> 127.0.0.1
            "::127.0.0.1",        // v4-compatible -> 127.0.0.1
            "64:ff9b::a00:1",     // NAT64 -> 10.0.0.1 (private)
            "2002:c0a8:101::",    // 6to4 -> 192.168.1.1 (private)
            "::ffff:192.168.1.1", // v4-mapped private
        ] {
            let ip: IpAddr = s.parse().expect("valid IPv6 literal");
            assert!(ip_is_internal(ip), "{s} should be internal");
        }

        // Raw internal V4/V6 literals stay flagged.
        for s in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.1.1",
            "0.0.0.0",
            "100.64.0.1",    // CGNAT (RFC 6598)
            "100.100.100.1", // CGNAT mid-range
            "::1",
            "fe80::1",
            "fc00::1",
        ] {
            let ip: IpAddr = s.parse().expect("valid IP literal");
            assert!(ip_is_internal(ip), "{s} should be internal");
        }
    }

    #[test]
    fn ip_is_internal_allows_public_addresses() {
        // Public V4/V6 and the embedded forms carrying public V4 are allowed.
        for s in [
            "8.8.8.8",
            "1.1.1.1",
            "100.128.0.1",          // 100.128.x.x is outside CGNAT /10, public
            "100.63.255.255",       // just below CGNAT range, public
            "2001:4860:4860::8888", // Google public DNS, IPv6
            "64:ff9b::808:808",     // NAT64 -> 8.8.8.8 (public)
            "2002:0808:0808::",     // 6to4 -> 8.8.8.8 (public)
            "::8.8.8.8",            // v4-compatible -> 8.8.8.8 (public)
        ] {
            let ip: IpAddr = s.parse().expect("valid IP literal");
            assert!(!ip_is_internal(ip), "{s} should be allowed (public)");
        }
        // The decimal/hex public encoding too.
        assert!(!ip_is_internal(
            parse_host_as_ip("0x08080808").expect("decodes")
        ));
    }

    #[test]
    fn validate_repo_url_rejects_alternate_encoded_internal_hosts() {
        // git/ssh are non-special schemes, so `url::Url` keeps these numeric
        // hosts as opaque strings — exactly the bypass these checks close.
        for url in [
            "git://2130706433/repo",
            "ssh://0x7f000001/repo",
            "git://017700000001/repo",
            "git://[64:ff9b::7f00:1]/repo",
            "git://[2002:7f00:1::]/repo",
            "git://[::127.0.0.1]/repo",
        ] {
            assert!(
                validate_repo_url(url).is_err(),
                "expected {url} to be rejected"
            );
        }
    }

    #[test]
    fn any_resolved_ip_is_internal_checks_each_address() {
        // Mixed list with one internal address → rejected.
        let mixed = [
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
        ];
        assert!(any_resolved_ip_is_internal(&mixed));

        // All-public list → allowed.
        let public = [
            IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
            IpAddr::V6("2001:4860:4860::8888".parse().unwrap()),
        ];
        assert!(!any_resolved_ip_is_internal(&public));

        // Empty list (no addresses) → not internal by itself, but callers
        // should never reach this state: resolve_host now returns Err on
        // failure (fail-closed), so an empty vec only arises from a literal IP.
        assert!(!any_resolved_ip_is_internal(&[]));
    }

    #[test]
    fn host_to_resolve_skips_ip_literals() {
        // DNS names need resolve-time validation.
        assert_eq!(
            host_to_resolve("https://github.com/acme/api.git"),
            Some("github.com".to_string())
        );
        // Literal and alternate-encoded IPs are already checked synchronously,
        // so they need no DNS lookup.
        assert_eq!(host_to_resolve("https://93.184.216.34/repo"), None);
        assert_eq!(host_to_resolve("git://2130706433/repo"), None);
        assert_eq!(host_to_resolve("https://[2606:2800:220:1::1]/repo"), None);
    }

    #[test]
    fn config_repo_url_allowed_rejects_internal_and_accepts_public() {
        // Internal/private targets declared in config must be skipped by reload.
        assert!(!config_repo_url_allowed("http://localhost/repo.git"));
        assert!(!config_repo_url_allowed("https://127.0.0.1/repo.git"));
        assert!(!config_repo_url_allowed(
            "http://169.254.169.254/latest/meta-data"
        ));
        assert!(!config_repo_url_allowed("https://10.0.0.5/internal.git"));
        // Alternate-encoded loopback (decimal) must also be rejected.
        assert!(!config_repo_url_allowed("git://2130706433/repo"));
        // Public HTTPS repos remain allowed.
        assert!(config_repo_url_allowed("https://github.com/acme/api.git"));
    }

    // ── guard_git_url (offline, IP-literal hosts only — no live DNS) ─────────

    #[test]
    fn guard_git_url_rejects_file_scheme() {
        // Defense-in-depth: the last-line-of-defense guard must itself reject
        // file:// (arbitrary local-repo disclosure), not fail open and rely on
        // the entry-point scheme allowlist. Any future caller reaching the guard
        // without the entry-point check must still be stopped here.
        match guard_git_url("file:///tmp/some/repo") {
            Err(SsrfError::UnsupportedScheme(s)) => assert_eq!(s, "file"),
            other => panic!("expected UnsupportedScheme(\"file\"), got {other:?}"),
        }
    }

    #[test]
    fn guard_git_url_rejects_internal_ip_literals() {
        for url in [
            "https://127.0.0.1/x",
            "http://10.0.0.1/x",
            "https://[::1]/x",
            "ssh://192.168.1.1/x",
            "https://2130706433/x", // alternate-encoded loopback
        ] {
            assert!(guard_git_url(url).is_err(), "expected {url} to be rejected");
        }
    }

    #[test]
    fn guard_git_url_rejects_unsupported_schemes() {
        for url in ["git://github.com/x", "ftp://example.com/x"] {
            match guard_git_url(url) {
                Err(SsrfError::UnsupportedScheme(_)) => {}
                other => panic!("expected UnsupportedScheme for {url}, got {other:?}"),
            }
        }
    }

    #[test]
    fn guard_git_url_pins_public_ip_literal() {
        // A public IP literal host resolves to itself → Ok with pin args.
        let guard = guard_git_url("https://93.184.216.34/x").expect("public IP literal allowed");
        assert_eq!(
            guard.config_args,
            vec![
                "-c".to_string(),
                "http.curloptResolve=93.184.216.34:443:93.184.216.34".to_string(),
                "-c".to_string(),
                "http.followRedirects=false".to_string(),
            ]
        );

        // Explicit port is reflected in the pin.
        let guard =
            guard_git_url("http://93.184.216.34:8080/x").expect("public IP literal allowed");
        assert_eq!(
            guard.config_args,
            vec![
                "-c".to_string(),
                "http.curloptResolve=93.184.216.34:8080:93.184.216.34".to_string(),
                "-c".to_string(),
                "http.followRedirects=false".to_string(),
            ]
        );
    }

    #[test]
    fn resolve_config_arg_formats_v4_and_v6() {
        assert_eq!(
            resolve_config_arg(
                "github.com",
                443,
                IpAddr::V4(Ipv4Addr::new(140, 82, 112, 3))
            ),
            "http.curloptResolve=github.com:443:140.82.112.3"
        );
        // IPv6 addresses are bracketed.
        let v6: IpAddr = "2606:2800:220:1::1".parse().unwrap();
        assert_eq!(
            resolve_config_arg("example.com", 443, v6),
            "http.curloptResolve=example.com:443:[2606:2800:220:1::1]"
        );
    }

    /// nw-876: `\` is a path separator to the `url` crate but userinfo to
    /// libcurl, so `host\@internal` validated as `host` while git dialed
    /// `internal`. Both parsers must see the same host, so such URLs are
    /// rejected for http, https and ssh, in raw and percent-encoded form.
    #[test]
    fn backslash_userinfo_url_is_rejected_nw_876() {
        for url in [
            "http://github.com\\@127.0.0.1:18599/x.git",
            "https://github.com\\@127.0.0.1/x.git",
            "https://github.com%5c@127.0.0.1/x.git",
            "https://github.com%5C@169.254.169.254/x.git",
            "ssh://git\\@127.0.0.1/x.git",
            "https://github.com/a\\b.git",
        ] {
            assert!(validate_repo_url(url).is_err(), "{url} must be rejected");
            assert!(!config_repo_url_allowed(url), "{url} config gate");
            assert!(guard_git_url(url).is_err(), "{url} must fail the guard");
        }
        // Ordinary userinfo is untouched.
        assert!(validate_repo_url("https://user@github.com/acme/api.git").is_ok());
        assert!(validate_repo_url("https://user@github.com/x").is_ok());
        // Hostless and multi-`@` forms are refused.
        for url in [
            "ssh:foo",
            "https://a@b@127.0.0.1/x",
            "https://github.com@127.0.0.1@evil.example/x",
        ] {
            assert!(validate_repo_url(url).is_err(), "{url} must be rejected");
        }
    }

    /// nw-877: ranges the original table missed (cloud metadata, benchmarking,
    /// "this network", reserved/multicast/documentation, IPv6 site-local etc.).
    #[test]
    fn denylist_covers_metadata_and_special_use_ranges_nw_877() {
        for s in [
            "192.0.0.192",
            "168.63.129.16",
            "198.18.0.1",
            "198.19.255.254",
            "0.1.2.3",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.5",
            "224.0.0.1",
            "239.255.255.255",
            "240.0.0.1",
            "255.255.255.255",
            "fec0::1",
            "ff02::1",
            "64:ff9b:1::1",
            "2001:db8::1",
        ] {
            let ip: IpAddr = s.parse().unwrap();
            assert!(ip_is_internal(ip), "{s} must be internal");
            let host = if ip.is_ipv6() {
                format!("[{s}]")
            } else {
                s.to_string()
            };
            assert!(
                validate_repo_url(&format!("http://{host}/")).is_err(),
                "{s} must be rejected as a repo host"
            );
        }
        // Neighbours of the new ranges stay public.
        for s in [
            "168.63.129.17",
            "198.17.255.255",
            "198.20.0.1",
            "192.0.1.1",
            "1.2.3.4",
        ] {
            let ip: IpAddr = s.parse().unwrap();
            assert!(!ip_is_internal(ip), "{s} must stay public");
        }
    }
}
