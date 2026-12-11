//! Manages the app's own XDG autostart entry ("Mit Plasma starten").

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const FILE_NAME: &str = "kdetaskbarsync.desktop";

/// Handle to an autostart `.desktop` file at a specific path.
#[derive(Debug, Clone)]
pub struct Autostart {
    path: PathBuf,
}

impl Autostart {
    /// Uses an explicit file path (mainly for tests).
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    /// `$XDG_CONFIG_HOME/autostart/kdetaskbarsync.desktop`, falling back to
    /// `$HOME/.config/autostart/...`.
    pub fn default_location() -> io::Result<Self> {
        let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => {
                let home = std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            "neither XDG_CONFIG_HOME nor HOME is set",
                        )
                    })?;
                PathBuf::from(home).join(".config")
            }
        };
        Ok(Self::at(base.join("autostart").join(FILE_NAME)))
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_enabled(&self) -> bool {
        self.path.is_file()
    }

    /// Writes the entry for the currently running binary.
    pub fn enable(&self) -> io::Result<()> {
        let exe = std::env::current_exe()?;
        self.enable_with_exe(&exe)
    }

    pub fn enable_with_exe(&self, exe: &Path) -> io::Result<()> {
        let content = desktop_entry(exe);
        let dir = self
            .path
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
        fs::create_dir_all(dir)?;
        // Write to a temp file in the same directory, then rename atomically.
        let tmp = dir.join(format!(".{FILE_NAME}.{}.tmp", std::process::id()));
        if let Err(e) = fs::write(&tmp, content).and_then(|()| fs::rename(&tmp, &self.path)) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }

    /// Removes the entry; a missing file is not an error.
    pub fn disable(&self) -> io::Result<()> {
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

pub fn is_enabled() -> bool {
    Autostart::default_location().is_ok_and(|a| a.is_enabled())
}

pub fn enable() -> io::Result<()> {
    Autostart::default_location()?.enable()
}

pub fn disable() -> io::Result<()> {
    Autostart::default_location()?.disable()
}

/// Quotes an Exec argument per the Desktop Entry spec, and escapes
/// backslashes for the string value layer.
fn exec_quote(arg: &str) -> String {
    const SPECIAL: &[char] = &[
        ' ', '\t', '\n', '"', '\'', '\\', '>', '<', '~', '|', '&', ';', '$', '*', '?', '#', '(',
        ')', '`',
    ];
    if !arg.contains(SPECIAL) && !arg.contains('%') {
        return arg.to_string();
    }
    let mut q = String::from("\"");
    for c in arg.chars() {
        match c {
            '"' | '`' | '$' | '\\' => {
                q.push('\\');
                q.push(c);
            }
            '%' => q.push_str("%%"),
            _ => q.push(c),
        }
    }
    q.push('"');
    // The quoted string is itself a desktop-file string value: double backslashes.
    q.replace('\\', "\\\\")
}

fn desktop_entry(exe: &Path) -> String {
    let exec = exec_quote(&exe.to_string_lossy());
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=KDE Taskbar Sync\n\
         Comment=Hält Taskleiste und System-Tray auf allen Monitoren synchron\n\
         Exec={exec}\n\
         Icon=kdetaskbarsync\n\
         Terminal=false\n\
         Categories=Utility;\n\
         X-GNOME-Autostart-enabled=true\n\
         X-KDE-autostart-phase=2\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_autostart(tag: &str) -> (Autostart, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("kdetaskbarsync-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        (Autostart::at(root.join("autostart").join(FILE_NAME)), root)
    }

    #[test]
    fn enable_then_disable() {
        let (a, root) = temp_autostart("toggle");
        assert!(!a.is_enabled());
        a.enable_with_exe(Path::new("/usr/bin/kdetaskbarsync"))
            .unwrap();
        assert!(a.is_enabled());
        let content = fs::read_to_string(a.path()).unwrap();
        assert!(content.contains("\nExec=/usr/bin/kdetaskbarsync\n"));
        assert!(content.contains("\nIcon=kdetaskbarsync\n"));
        assert!(content.contains("X-KDE-autostart-phase=2"));
        a.disable().unwrap();
        assert!(!a.is_enabled());
        a.disable().unwrap();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn exec_with_spaces_is_quoted() {
        assert_eq!(exec_quote("/opt/my app/bin"), "\"/opt/my app/bin\"");
        assert_eq!(exec_quote("/usr/bin/x"), "/usr/bin/x");
    }

    #[test]
    fn enable_overwrites_existing() {
        let (a, root) = temp_autostart("overwrite");
        a.enable_with_exe(Path::new("/a")).unwrap();
        a.enable_with_exe(Path::new("/b")).unwrap();
        assert!(fs::read_to_string(a.path()).unwrap().contains("Exec=/b\n"));
        let _ = fs::remove_dir_all(root);
    }
}
