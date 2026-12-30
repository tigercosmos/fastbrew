//! Shell-specific command lines: a port of `Library/Homebrew/utils/shell.rb`.
//!
//! Everything here is text Homebrew prints for the user to paste, so it has to
//! be quoted the way the user's own shell reads it.

use std::path::Path;

/// `Utils::Shell::SHELL_PROFILE_MAP`.
const PROFILES: &[(&str, &str)] = &[
    ("bash", "~/.profile"),
    ("csh", "~/.cshrc"),
    ("fish", "~/.config/fish/config.fish"),
    ("ksh", "~/.kshrc"),
    ("mksh", "~/.kshrc"),
    (
        "pwsh",
        "~/.config/powershell/Microsoft.PowerShell_profile.ps1",
    ),
    ("rc", "~/.rcrc"),
    ("sh", "~/.profile"),
    ("tcsh", "~/.tcshrc"),
    ("zsh", "~/.zshrc"),
];

/// The user's shell and the environment that decides its profile file.
#[derive(Debug, Clone, Default)]
pub struct Shell {
    /// `Utils::Shell.preferred`: `None` for a shell Homebrew does not know.
    name: Option<&'static str>,
    home: String,
    zdotdir: Option<String>,
}

impl Shell {
    /// The shell `$SHELL` names.
    pub fn preferred() -> Shell {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Shell::new(
            &var("SHELL").unwrap_or_default(),
            &var("HOME").unwrap_or_default(),
            var("HOMEBREW_ZDOTDIR").or_else(|| var("ZDOTDIR")),
        )
    }

    pub fn new(path: &str, home: &str, zdotdir: Option<String>) -> Shell {
        // `Shell.from_path` drops a version suffix such as `zsh-5.2`.
        let base = path.rsplit('/').next().unwrap_or("");
        let base = base.split('-').next().unwrap_or("");
        Shell {
            name: PROFILES
                .iter()
                .map(|(name, _)| *name)
                .find(|name| *name == base),
            home: home.to_string(),
            zdotdir,
        }
    }

    pub fn name(&self) -> Option<&'static str> {
        self.name
    }

    /// `Utils::Shell.export_value`.
    pub fn export_value(&self, key: &str, value: &str) -> String {
        match self.name {
            Some("bash" | "ksh" | "mksh" | "sh" | "zsh") => {
                format!("export {key}={}", sh_quote(value))
            }
            Some("fish") => format!("set -gx {key} {}", sh_quote(value)),
            Some("pwsh") => format!("$env:{key} = {}", pwsh_quote(value)),
            Some("rc") => format!("{key}=({})", pwsh_quote(value)),
            Some("csh" | "tcsh") => format!("setenv {key} {};", csh_quote(value)),
            _ => String::new(),
        }
    }

    /// `Utils::Shell.prepend_path_in_profile`.
    pub fn prepend_path_in_profile(&self, path: &Path) -> String {
        let path = path.to_string_lossy();
        let target = self.profile_redirect_target();
        match self.name {
            Some("pwsh") => format!(
                "{} >> {target}",
                pwsh_quote(&format!(
                    "$env:PATH = {} + \":$env:PATH\"",
                    pwsh_quote(&path)
                ))
            ),
            Some("rc") => format!(
                "echo {} >> {target}",
                pwsh_quote(&format!("path=({} $path)", pwsh_quote(&path)))
            ),
            Some("csh" | "tcsh") => format!(
                "printf '%s\\n' {} >> {target}",
                csh_quote(&format!("setenv PATH {}:$PATH", csh_quote(&path)))
            ),
            Some("fish") => format!("fish_add_path {}", sh_quote(&path)),
            _ => format!(
                "printf '%s\\n' {} >> {target}",
                sh_quote(&format!("export PATH={}:$PATH", sh_quote(&path)))
            ),
        }
    }

    /// `Utils::Shell.profile`.
    fn profile(&self) -> String {
        let existing = |file: &str| {
            let path = format!("{}/{file}", self.home);
            Path::new(&path).exists().then_some(path)
        };
        let found = match self.name {
            Some("bash") => existing(".bash_profile"),
            Some("pwsh") => existing(".config/powershell/Microsoft.PowerShell_profile.ps1"),
            Some("rc") => existing(".rcrc"),
            Some("zsh") => self.zdotdir.as_ref().map(|dir| format!("{dir}/.zshrc")),
            _ => None,
        };
        found.unwrap_or_else(|| {
            let name = self.name.unwrap_or("sh");
            PROFILES
                .iter()
                .find(|(shell, _)| *shell == name)
                .map(|(_, profile)| (*profile).to_string())
                .unwrap_or_else(|| "~/.profile".to_string())
        })
    }

    fn profile_redirect_target(&self) -> String {
        let target = self.profile();
        match self.name {
            Some("rc" | "pwsh") if target.starts_with("~/") => target,
            Some("rc" | "pwsh") => pwsh_quote(&target),
            Some("csh" | "tcsh") => csh_quote(&target),
            _ => sh_quote(&target),
        }
    }
}

/// Ruby's `Shellwords.escape`.
fn shellescape(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\n' => out.push_str("'\n'"),
            c if c.is_ascii_alphanumeric() || "_-.,:+/@".contains(c) => out.push(c),
            c => {
                out.push('\\');
                out.push(c);
            }
        }
    }
    out
}

/// `Utils::Shell.sh_quote`: `Shellwords.escape`, leaving `~` to expand.
pub fn sh_quote(value: &str) -> String {
    shellescape(value).replace("\\~", "~")
}

fn csh_quote(value: &str) -> String {
    sh_quote(value).replace("'\n'", "'\\\n'")
}

/// PowerShell and rc single-quoted strings escape `'` as `''`.
fn pwsh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(path: &str) -> Shell {
        Shell::new(path, "/nonexistent", None)
    }

    #[test]
    fn quotes_for_the_users_shell() {
        let bin = Path::new("/opt/homebrew/opt/a b/bin");
        assert_eq!(
            shell("/bin/zsh").prepend_path_in_profile(bin),
            r"printf '%s\n' export\ PATH\=/opt/homebrew/opt/a\\\ b/bin:\$PATH >> ~/.zshrc"
        );
        assert_eq!(
            shell("/opt/homebrew/bin/fish").prepend_path_in_profile(bin),
            r"fish_add_path /opt/homebrew/opt/a\ b/bin"
        );
        assert_eq!(
            shell("/bin/tcsh").prepend_path_in_profile(Path::new("/p/bin")),
            r"printf '%s\n' setenv\ PATH\ /p/bin:\$PATH >> ~/.tcshrc"
        );
        assert_eq!(
            shell("pwsh").prepend_path_in_profile(Path::new("/p/bin")),
            "'$env:PATH = ''/p/bin'' + \":$env:PATH\"' >> ~/.config/powershell/Microsoft.PowerShell_profile.ps1"
        );
        // An unknown shell falls back to `~/.profile`.
        assert_eq!(
            shell("/bin/nonesuch").prepend_path_in_profile(Path::new("/p/bin")),
            r"printf '%s\n' export\ PATH\=/p/bin:\$PATH >> ~/.profile"
        );
    }

    #[test]
    fn exports_values() {
        let value = "-L/p/opt/x/lib";
        assert_eq!(
            shell("/bin/zsh-5.2").export_value("LDFLAGS", value),
            "export LDFLAGS=-L/p/opt/x/lib"
        );
        assert_eq!(
            shell("fish").export_value("LDFLAGS", value),
            "set -gx LDFLAGS -L/p/opt/x/lib"
        );
        assert_eq!(
            shell("csh").export_value("LDFLAGS", value),
            "setenv LDFLAGS -L/p/opt/x/lib;"
        );
        assert_eq!(shell("").export_value("LDFLAGS", value), "");
    }

    #[test]
    fn profile_follows_the_files_that_exist() {
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_str().unwrap();
        assert_eq!(Shell::new("bash", home_path, None).profile(), "~/.profile");
        std::fs::write(home.path().join(".bash_profile"), "").unwrap();
        assert_eq!(
            Shell::new("bash", home_path, None).profile(),
            format!("{home_path}/.bash_profile")
        );
        assert_eq!(
            Shell::new("zsh", home_path, Some("/z".into())).profile(),
            "/z/.zshrc"
        );
    }
}
