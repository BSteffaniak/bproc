//! Command-line redaction: process arguments often carry tokens and
//! passwords (`--token=…`, `PGPASSWORD=…`, `https://user:pass@host`), which
//! must not reach the model unless the user allows it.

/// Placeholder for a removed value.
pub const REDACTED: &str = "[redacted]";

/// Words that mark an argument's value as secret.
const SECRET_WORDS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "pwd",
    "apikey",
    "api_key",
    "api-key",
    "auth",
    "credential",
    "private",
    "session",
    "cookie",
    "key",
];

fn is_secret_name(name: &str) -> bool {
    let name = name.trim_start_matches('-').to_ascii_lowercase();
    SECRET_WORDS.iter().any(|word| {
        name == *word
            || name.ends_with(&format!("_{word}"))
            || name.ends_with(&format!("-{word}"))
            || name.starts_with(&format!("{word}_"))
            || name.starts_with(&format!("{word}-"))
            || (word.len() > 4 && name.contains(word))
    })
}

/// `user:password@` in a URL becomes `user:[redacted]@`.
fn redact_url(arg: &str) -> String {
    let Some(scheme) = arg.find("://") else {
        return arg.to_string();
    };
    let rest = &arg[scheme + 3..];
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let Some(at) = rest[..authority_end].rfind('@') else {
        return arg.to_string();
    };
    let userinfo = &rest[..at];
    let Some(colon) = userinfo.find(':') else {
        return arg.to_string();
    };
    format!(
        "{}{}:{REDACTED}{}",
        &arg[..scheme + 3],
        &userinfo[..colon],
        &rest[at..]
    )
}

/// Redact the secret values in `args` (a process's argv).
#[must_use]
pub fn redact_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut hide_next = false;
    for arg in args {
        if hide_next {
            hide_next = false;
            if !arg.starts_with('-') {
                out.push(REDACTED.to_string());
                continue;
            }
        }
        if let Some((name, _)) = arg.split_once('=')
            && is_secret_name(name)
        {
            out.push(format!("{name}={REDACTED}"));
            continue;
        }
        if arg.starts_with('-') && is_secret_name(arg) {
            hide_next = true;
        }
        out.push(redact_url(arg));
    }
    out
}

/// Redact the secret values in a command line already joined with spaces.
#[must_use]
pub fn redact_command(command: &str) -> String {
    let args: Vec<String> = command.split(' ').map(str::to_string).collect();
    redact_args(&args).join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> Vec<String> {
        text.split(' ').map(str::to_string).collect()
    }

    #[test]
    fn secret_flags_lose_their_values() {
        assert_eq!(
            redact_args(&args("node server.js --token=abc --port=80")).join(" "),
            "node server.js --token=[redacted] --port=80"
        );
        assert_eq!(
            redact_args(&args("mysql -u root --password hunter2 db")).join(" "),
            "mysql -u root --password [redacted] db"
        );
        assert_eq!(
            redact_command("env GITHUB_TOKEN=ghp_x AWS_SECRET_ACCESS_KEY=y run"),
            "env GITHUB_TOKEN=[redacted] AWS_SECRET_ACCESS_KEY=[redacted] run"
        );
        assert_eq!(
            redact_command("app --api-key k --verbose"),
            "app --api-key [redacted] --verbose"
        );
    }

    #[test]
    fn urls_keep_the_host_and_lose_the_password() {
        assert_eq!(
            redact_command("psql postgres://admin:s3cret@db.local:5432/app"),
            "psql postgres://admin:[redacted]@db.local:5432/app"
        );
        assert_eq!(
            redact_command("curl https://example.com/a@b"),
            "curl https://example.com/a@b"
        );
    }

    #[test]
    fn ordinary_arguments_stay() {
        let plain = "cargo build --release --keyboard-layout us --monkey";
        assert_eq!(redact_command(plain), plain);
        // A flag that names a secret followed by another flag hides nothing.
        assert_eq!(
            redact_command("ssh --auth --verbose host"),
            "ssh --auth --verbose host"
        );
    }
}
