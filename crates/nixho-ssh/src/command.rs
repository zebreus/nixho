/// Classified SSH exec command from nixos-rebuild or nix tooling.
#[derive(Debug, PartialEq, Eq)]
pub enum ExecCommand<'a> {
    /// `nix-store --serve [--write]` — Nix store protocol over stdin/stdout
    NixStoreServe { write: bool },
    /// `nix-daemon --stdio` — Nix daemon protocol over stdin/stdout
    NixDaemonStdio,
    /// `nix-env -p <profile> --set <path>` — set system profile
    NixEnvSet { profile: &'a str, path: &'a str },
    /// Activation: `switch-to-configuration <action>` (possibly wrapped in systemd-run or sudo)
    Activation { action: &'a str },
    /// Unrecognized command
    Unknown(&'a str),
}

pub fn classify(cmd: &str) -> ExecCommand<'_> {
    let trimmed = cmd.trim();

    if is_nix_store_serve(trimmed) {
        return ExecCommand::NixStoreServe {
            write: trimmed.contains("--write"),
        };
    }

    if is_nix_daemon_stdio(trimmed) {
        return ExecCommand::NixDaemonStdio;
    }

    if let Some(nix_env) = parse_nix_env_set(trimmed) {
        return nix_env;
    }

    if let Some(activation) = parse_activation(trimmed) {
        return activation;
    }

    ExecCommand::Unknown(trimmed)
}

fn is_nix_store_serve(cmd: &str) -> bool {
    let words: Vec<&str> = shell_words(cmd);
    words
        .iter()
        .any(|w| *w == "nix-store" || w.ends_with("/nix-store"))
        && words.contains(&"--serve")
}

fn is_nix_daemon_stdio(cmd: &str) -> bool {
    let words: Vec<&str> = shell_words(cmd);
    words
        .iter()
        .any(|w| *w == "nix-daemon" || w.ends_with("/nix-daemon"))
        && words.contains(&"--stdio")
}

fn parse_nix_env_set<'a>(cmd: &'a str) -> Option<ExecCommand<'a>> {
    let words: Vec<&str> = shell_words(cmd);
    let has_nix_env = words
        .iter()
        .any(|w| *w == "nix-env" || w.ends_with("/nix-env"));
    if !has_nix_env {
        return None;
    }

    let mut profile = None;
    let mut set_path = None;
    let mut iter = words.iter().peekable();
    while let Some(&word) = iter.next() {
        if (word == "-p" || word == "--profile")
            && let Some(&&next) = iter.peek()
        {
            profile = Some(next);
            iter.next();
        } else if word == "--set"
            && let Some(&&next) = iter.peek()
        {
            set_path = Some(next);
            iter.next();
        }
    }

    match (profile, set_path) {
        (Some(p), Some(s)) => Some(ExecCommand::NixEnvSet {
            profile: p,
            path: s,
        }),
        _ => None,
    }
}

fn parse_activation<'a>(cmd: &'a str) -> Option<ExecCommand<'a>> {
    let words: Vec<&str> = shell_words(cmd);
    // Look for switch-to-configuration as a word or path suffix
    let idx = words
        .iter()
        .position(|w| *w == "switch-to-configuration" || w.ends_with("/switch-to-configuration"))?;
    let action = words.get(idx + 1)?;
    Some(ExecCommand::Activation { action })
}

/// Naive shell word splitting (splits on whitespace, doesn't handle quoting).
/// Sufficient for the commands nixos-rebuild sends.
fn shell_words(cmd: &str) -> Vec<&str> {
    cmd.split_whitespace().collect()
}

/// Rewrite a `nix-env -p <profile> --set <path>` command so the profile
/// path is namespaced under `/nix/var/nix/profiles/nixho/<hostname>/`.
pub fn rewrite_profile_command(cmd: &str, hostname: &str) -> String {
    const SYSTEM_PROFILE: &str = "/nix/var/nix/profiles/system";
    let namespaced = format!("/nix/var/nix/profiles/nixho/{hostname}/system");
    cmd.replace(SYSTEM_PROFILE, &namespaced)
}

/// Extract the system store path from an activation command.
/// The path is the word ending in `/switch-to-configuration` minus that suffix,
/// i.e. `/nix/store/...-nixos-system-...`.
pub fn extract_system_path(cmd: &str) -> Option<&str> {
    let words: Vec<&str> = shell_words(cmd);
    for word in &words {
        if word.ends_with("/bin/switch-to-configuration")
            || word.ends_with("/switch-to-configuration")
        {
            return word
                .rsplit_once("/bin/switch-to-configuration")
                .or_else(|| word.rsplit_once("/switch-to-configuration"))
                .map(|(prefix, _)| prefix);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_nix_store_serve() {
        assert_eq!(
            classify("nix-store --serve"),
            ExecCommand::NixStoreServe { write: false }
        );
        assert_eq!(
            classify("nix-store --serve --write"),
            ExecCommand::NixStoreServe { write: true }
        );
    }

    #[test]
    fn classify_nix_store_serve_full_path() {
        assert_eq!(
            classify("/nix/store/abc-nix-2.28/bin/nix-store --serve --write"),
            ExecCommand::NixStoreServe { write: true }
        );
    }

    #[test]
    fn classify_nix_daemon_stdio() {
        assert_eq!(classify("nix-daemon --stdio"), ExecCommand::NixDaemonStdio);
    }

    #[test]
    fn classify_nix_env_set() {
        let cmd = "nix-env -p /nix/var/nix/profiles/system --set /nix/store/abc-nixos-system";
        assert_eq!(
            classify(cmd),
            ExecCommand::NixEnvSet {
                profile: "/nix/var/nix/profiles/system",
                path: "/nix/store/abc-nixos-system"
            }
        );
    }

    #[test]
    fn classify_switch_to_configuration() {
        let cmd = "/nix/store/abc-nixos-system/bin/switch-to-configuration switch";
        assert_eq!(classify(cmd), ExecCommand::Activation { action: "switch" });
    }

    #[test]
    fn classify_systemd_run_activation() {
        let cmd = "systemd-run -E LOCALE_ARCHIVE -E NIXOS_INSTALL_BOOTLOADER \
                   --collect --no-ask-password --pipe --quiet --service-type=exec \
                   --unit=nixos-rebuild-switch-to-configuration \
                   /nix/store/xyz/bin/switch-to-configuration switch";
        assert_eq!(classify(cmd), ExecCommand::Activation { action: "switch" });
    }

    #[test]
    fn classify_sudo_activation() {
        let cmd = "sudo /nix/store/xyz/bin/switch-to-configuration test";
        assert_eq!(classify(cmd), ExecCommand::Activation { action: "test" });
    }

    #[test]
    fn classify_unknown() {
        assert!(matches!(classify("ls -la"), ExecCommand::Unknown(_)));
    }

    #[test]
    fn rewrite_profile() {
        let cmd = "nix-env -p /nix/var/nix/profiles/system --set /nix/store/abc";
        let rewritten = rewrite_profile_command(cmd, "myhost");
        assert!(rewritten.contains("/nix/var/nix/profiles/nixho/myhost/system"));
        assert!(!rewritten.contains("/nix/var/nix/profiles/system "));
    }

    #[test]
    fn extract_system_path_from_activation() {
        let cmd = "/nix/store/abc-nixos-system/bin/switch-to-configuration switch";
        assert_eq!(
            extract_system_path(cmd),
            Some("/nix/store/abc-nixos-system")
        );
    }

    #[test]
    fn extract_system_path_from_systemd_run() {
        let cmd = "systemd-run --pipe /nix/store/xyz-system/bin/switch-to-configuration switch";
        assert_eq!(extract_system_path(cmd), Some("/nix/store/xyz-system"));
    }
}
