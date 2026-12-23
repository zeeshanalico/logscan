//! Quotes a path for the commands that logscan suggests, so they can be pasted into a shell.

/// Quote `path` for the usual shells of this system, if it needs it.
pub fn for_shell(path: &str) -> String {
    if cfg!(windows) {
        windows(path)
    } else {
        unix(path)
    }
}

/// Single quotes keep everything literal. A single quote itself has to go outside them.
fn unix(path: &str) -> String {
    if is_plain(path, "_-./:@%+=,") {
        return path.to_string();
    }
    format!("'{}'", path.replace('\'', r"'\''"))
}

/// Double quotes work in both PowerShell and cmd, and a Windows path can't contain one.
fn windows(path: &str) -> String {
    if is_plain(path, r"_-./\:~") {
        return path.to_string();
    }
    format!("\"{path}\"")
}

fn is_plain(path: &str, allowed: &str) -> bool {
    path.chars()
        .all(|c| c.is_alphanumeric() || allowed.contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_paths_are_not_quoted() {
        for path in [
            "-",
            "app.log",
            "/var/log/nginx/error.log-2026",
            "logs/héllo.log",
        ] {
            assert_eq!(unix(path), path);
            assert_eq!(windows(path), path);
        }
        assert_eq!(windows(r"C:\Logs\app.log"), r"C:\Logs\app.log");
    }

    #[test]
    fn other_paths_are_quoted() {
        assert_eq!(unix("my app/app.log"), "'my app/app.log'");
        assert_eq!(unix("it's $HOME.log"), r"'it'\''s $HOME.log'");
        assert_eq!(windows(r"C:\my app\app.log"), r#""C:\my app\app.log""#);
        assert_eq!(windows("app(1).log"), r#""app(1).log""#);
    }
}
