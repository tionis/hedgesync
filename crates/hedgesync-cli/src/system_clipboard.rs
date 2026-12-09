//! The system clipboard through the usual command line tools: wl-copy and
//! wl-paste (Wayland), xclip or xsel (X11), pbcopy and pbpaste (macOS),
//! PowerShell (Windows). HEDGESYNC_CLIP_COPY_CMD, HEDGESYNC_CLIP_PASTE_CMD
//! and HEDGESYNC_CLIP_TYPES_CMD override them (shell commands; copy reads
//! stdin), and HEDGESYNC_CLIP_IMAGE_COPY_CMD / HEDGESYNC_CLIP_IMAGE_PASTE_CMD
//! do the same for PNG images (bytes on stdin / stdout).

use std::process::Command;
use std::time::Duration;

use regex::Regex;

use crate::shell;

enum Backend {
    Custom {
        copy: Option<String>,
        paste: Option<String>,
        types: Option<String>,
        image_copy: Option<String>,
        image_paste: Option<String>,
    },
    Mac,
    Windows,
    Wayland,
    Xclip,
    Xsel,
}

pub struct SystemClipboard {
    backend: Backend,
}

const TEXT_TIMEOUT: Duration = Duration::from_secs(5);
const IMAGE_TIMEOUT: Duration = Duration::from_secs(10);

fn cmd(program: &str, args: &[&str]) -> Command {
    let mut c = Command::new(program);
    c.args(args);
    c
}

fn text(c: Command, input: &str) -> Option<String> {
    shell::run(c, input.as_bytes(), TEXT_TIMEOUT).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn bytes(c: Command, input: &[u8]) -> Option<Vec<u8>> {
    shell::run(c, input, IMAGE_TIMEOUT).ok().filter(|b| !b.is_empty())
}

fn lines(s: Option<String>) -> Option<Vec<String>> {
    s.map(|s| s.lines().map(|l| l.trim().to_owned()).filter(|l| !l.is_empty()).collect())
}

/// A file in a fresh temporary directory, removed afterwards.
fn with_temp_file<T>(name: &str, f: impl FnOnce(&std::path::Path) -> T) -> T {
    let mut buf = [0u8; 8];
    let _ = getrandom::fill(&mut buf);
    let rand: String = buf.iter().map(|b| format!("{b:02x}")).collect();
    let dir = std::env::temp_dir().join(format!("hedgesync-clip-{}-{rand}", std::process::id()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    let _ = builder.create(&dir);
    let out = f(&dir.join(name));
    let _ = std::fs::remove_dir_all(&dir);
    out
}

fn powershell(script: &str) -> Option<String> {
    let full = format!("[Console]::OutputEncoding = [Text.Encoding]::UTF8; {script}");
    text(cmd("powershell", &["-NoProfile", "-NonInteractive", "-STA", "-Command", &full]), "")
}

fn ps_quote(p: &std::path::Path) -> String {
    p.display().to_string().replace('\'', "''")
}

const MAC_TYPES: &str = "ObjC.import('AppKit'); var t = $.NSPasteboard.generalPasteboard.types; var o = []; \
    for (var i = 0; i < t.count; i++) o.push(ObjC.unwrap(t.objectAtIndex(i))); o.join(\"\\n\")";

impl SystemClipboard {
    /// The clipboard tool for this session, or None if none is found.
    pub fn detect() -> Option<Self> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let backend = if var("HEDGESYNC_CLIP_COPY_CMD").is_some() || var("HEDGESYNC_CLIP_PASTE_CMD").is_some() {
            Backend::Custom {
                copy: var("HEDGESYNC_CLIP_COPY_CMD"),
                paste: var("HEDGESYNC_CLIP_PASTE_CMD"),
                types: var("HEDGESYNC_CLIP_TYPES_CMD"),
                image_copy: var("HEDGESYNC_CLIP_IMAGE_COPY_CMD"),
                image_paste: var("HEDGESYNC_CLIP_IMAGE_PASTE_CMD"),
            }
        } else if cfg!(target_os = "macos") {
            Backend::Mac
        } else if cfg!(windows) {
            Backend::Windows
        } else if var("WAYLAND_DISPLAY").is_some() && shell::has("wl-copy") {
            Backend::Wayland
        } else if var("DISPLAY").is_some() && shell::has("xclip") {
            Backend::Xclip
        } else if var("DISPLAY").is_some() && shell::has("xsel") {
            Backend::Xsel
        } else {
            return None;
        };
        Some(SystemClipboard { backend })
    }

    pub fn name(&self) -> &'static str {
        match self.backend {
            Backend::Custom { .. } => "custom commands",
            Backend::Mac => "pbcopy",
            Backend::Windows => "PowerShell",
            Backend::Wayland => "wl-clipboard",
            Backend::Xclip => "xclip",
            Backend::Xsel => "xsel",
        }
    }

    pub fn copy(&self, t: &str) -> Result<(), String> {
        let ok = match &self.backend {
            Backend::Custom { copy, .. } => copy.as_ref().and_then(|c| text(shell::command(c), t)).is_some(),
            Backend::Mac => {
                // pbcopy picks the encoding from the locale; without one it mangles non-ASCII.
                let mut c = cmd("pbcopy", &[]);
                c.env("LC_CTYPE", "UTF-8");
                text(c, t).is_some()
            }
            Backend::Windows => with_temp_file("clip.txt", |file| {
                // Through a file: stdin and arguments would mangle the encoding or hit length limits.
                std::fs::write(file, t).is_ok()
                    && powershell(&format!(
                        "Set-Clipboard -Value ([IO.File]::ReadAllText('{}', [Text.Encoding]::UTF8))",
                        ps_quote(file)
                    ))
                    .is_some()
            }),
            Backend::Wayland => text(cmd("wl-copy", &[]), t).is_some(),
            Backend::Xclip => text(cmd("xclip", &["-selection", "clipboard", "-i"]), t).is_some(),
            Backend::Xsel => text(cmd("xsel", &["--clipboard", "--input"]), t).is_some(),
        };
        ok.then_some(()).ok_or_else(|| format!("Could not write the clipboard with {}", self.name()))
    }

    pub fn paste(&self) -> Option<String> {
        match &self.backend {
            Backend::Custom { paste, .. } => text(shell::command(paste.as_ref()?), ""),
            Backend::Mac => {
                let mut c = cmd("pbpaste", &[]);
                c.env("LC_CTYPE", "UTF-8");
                text(c, "")
            }
            Backend::Windows => powershell("$t = Get-Clipboard -Raw; if ($t) { [Console]::Out.Write($t) }"),
            // --type text: else an image alone would come back as "text".
            Backend::Wayland => text(cmd("wl-paste", &["--no-newline", "--type", "text"]), ""),
            Backend::Xclip => text(cmd("xclip", &["-selection", "clipboard", "-o"]), ""),
            Backend::Xsel => text(cmd("xsel", &["--clipboard", "--output"]), ""),
        }
    }

    /// The clipboard's content types; None where they cannot be listed.
    pub fn types(&self) -> Option<Vec<String>> {
        match &self.backend {
            Backend::Custom { types, .. } => lines(text(shell::command(types.as_ref()?), "")),
            Backend::Mac => lines(text(cmd("osascript", &["-l", "JavaScript", "-e", MAC_TYPES]), "")),
            Backend::Windows => lines(powershell(
                "Add-Type -AssemblyName System.Windows.Forms; $d = [Windows.Forms.Clipboard]::GetDataObject(); if ($d) { $d.GetFormats() -join \"`n\" }",
            )),
            Backend::Wayland => Some(lines(text(cmd("wl-paste", &["--list-types"]), "")).unwrap_or_default()),
            Backend::Xclip => {
                Some(lines(text(cmd("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"]), "")).unwrap_or_default())
            }
            Backend::Xsel => None,
        }
    }

    pub fn supports_images(&self) -> bool {
        match &self.backend {
            Backend::Custom { image_copy, image_paste, .. } => image_copy.is_some() || image_paste.is_some(),
            Backend::Xsel => false,
            _ => true,
        }
    }

    /// The clipboard's image as PNG, if it holds one.
    pub fn paste_image(&self) -> Option<Vec<u8>> {
        match &self.backend {
            Backend::Custom { image_paste, .. } => bytes(shell::command(image_paste.as_ref()?), &[]),
            Backend::Mac => with_temp_file("clip.png", |file| {
                let f = file.display();
                let c = cmd(
                    "osascript",
                    &[
                        "-e",
                        &format!("set f to open for access (POSIX file \"{f}\") with write permission"),
                        "-e",
                        "try",
                        "-e",
                        "write (the clipboard as «class PNGf») to f",
                        "-e",
                        "end try",
                        "-e",
                        "close access f",
                    ],
                );
                text(c, "")?;
                std::fs::read(file).ok().filter(|b| !b.is_empty())
            }),
            Backend::Windows => with_temp_file("clip.png", |file| {
                powershell(&format!(
                    "Add-Type -AssemblyName System.Windows.Forms, System.Drawing; $i = [Windows.Forms.Clipboard]::GetImage(); if ($i) {{ $i.Save('{}', [Drawing.Imaging.ImageFormat]::Png) }}",
                    ps_quote(file)
                ))?;
                std::fs::read(file).ok().filter(|b| !b.is_empty())
            }),
            Backend::Wayland => bytes(cmd("wl-paste", &["--type", "image/png"]), &[]),
            Backend::Xclip => bytes(cmd("xclip", &["-selection", "clipboard", "-t", "image/png", "-o"]), &[]),
            Backend::Xsel => None,
        }
    }

    pub fn copy_image(&self, png: &[u8]) -> Result<(), String> {
        let run = |c: Command| shell::run(c, png, IMAGE_TIMEOUT).is_ok();
        let ok = match &self.backend {
            Backend::Custom { image_copy, .. } => image_copy.as_ref().is_some_and(|c| run(shell::command(c))),
            Backend::Mac => with_temp_file("clip.png", |file| {
                std::fs::write(file, png).is_ok()
                    && text(
                        cmd(
                            "osascript",
                            &[
                                "-e",
                                &format!(
                                    "set the clipboard to (read (POSIX file \"{}\") as «class PNGf»)",
                                    file.display()
                                ),
                            ],
                        ),
                        "",
                    )
                    .is_some()
            }),
            Backend::Windows => with_temp_file("clip.png", |file| {
                std::fs::write(file, png).is_ok()
                    && powershell(&format!(
                        "Add-Type -AssemblyName System.Windows.Forms, System.Drawing; $i = [Drawing.Image]::FromFile('{}'); [Windows.Forms.Clipboard]::SetImage($i); $i.Dispose()",
                        ps_quote(file)
                    ))
                    .is_some()
            }),
            Backend::Wayland => run(cmd("wl-copy", &["--type", "image/png"])),
            Backend::Xclip => run(cmd("xclip", &["-selection", "clipboard", "-t", "image/png", "-i"])),
            Backend::Xsel => false,
        };
        ok.then_some(()).ok_or_else(|| format!("Could not write an image to the clipboard with {}", self.name()))
    }
}

/// Whether the clipboard's types include an image.
pub fn has_image(types: &[String]) -> bool {
    let re = Regex::new(r"(?i)^(image/png|public\.png|PNG|Bitmap|DeviceIndependentBitmap|System\.Drawing\.Bitmap)$")
        .unwrap();
    types.iter().any(|t| re.is_match(t))
}

/// Content types password managers set to mark an entry as secret: KDE's
/// hint (KeePassXC, Plasma), the nspasteboard.org types on macOS, and the
/// formats Windows clipboard history and monitors are told to skip.
pub fn is_concealed(types: &[String]) -> bool {
    let re = Regex::new(
        r"(?i)passwordManagerHint|org\.nspasteboard\.(Concealed|Transient|AutoGenerated)Type|ExcludeClipboardContentFromMonitorProcessing|Clipboard Viewer Ignore|CanIncludeInClipboardHistory|CanUploadToCloudClipboard",
    )
    .unwrap();
    types.iter().any(|t| re.is_match(t))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(t: &[&str]) -> Vec<String> {
        t.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn concealed() {
        assert!(is_concealed(&v(&["text/plain", "x-kde-passwordManagerHint"])));
        assert!(is_concealed(&v(&["org.nspasteboard.ConcealedType"])));
        assert!(is_concealed(&v(&["ExcludeClipboardContentFromMonitorProcessing", "UnicodeText"])));
        assert!(!is_concealed(&v(&["text/plain", "UTF8_STRING"])));
        assert!(!is_concealed(&v(&["public.utf8-plain-text", "NSStringPboardType"])));
        assert!(has_image(&v(&["image/png"])));
    }
}
