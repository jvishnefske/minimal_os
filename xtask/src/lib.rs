//! Host-side helpers for building and testing minimal_os.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use mos_core::cpio;

pub mod kernel_rust;

/// One thing to put in an initramfs.
#[derive(Debug, PartialEq, Eq)]
pub enum Entry {
    /// `dir/`: a directory
    Dir(String),
    /// `dst=src`: the host file `src` at path `dst`
    File(String, String),
    /// `dst->target`: a symbolic link
    Link(String, String),
    /// `dst:=text`: a file with the given contents (`\n` is a newline)
    Text(String, String),
}

/// Parse a command-line entry specification.
pub fn parse_entry(spec: &str) -> Result<Entry, String> {
    let clean = |p: &str| p.trim_matches('/').to_string();
    if let Some((dst, target)) = spec.split_once("->") {
        Ok(Entry::Link(clean(dst), target.to_string()))
    } else if let Some((dst, text)) = spec.split_once(":=") {
        Ok(Entry::Text(clean(dst), text.replace("\\n", "\n")))
    } else if let Some((dst, src)) = spec.split_once('=') {
        Ok(Entry::File(clean(dst), src.to_string()))
    } else if let Some(dir) = spec.strip_suffix('/') {
        Ok(Entry::Dir(clean(dir)))
    } else {
        Err(format!("bad entry {spec:?}: expected dir/, dst=src, dst->target or dst:=text"))
    }
}

/// What reading a host file gives: its bytes and whether it is executable.
pub type FileData = std::io::Result<(Vec<u8>, bool)>;

/// An archive under construction.
#[derive(Default)]
struct Archive {
    out: Vec<u8>,
    ino: u32,
    dirs: Vec<String>,
}

impl Archive {
    fn add(&mut self, name: &str, mode: u32, data: &[u8]) {
        self.ino += 1;
        cpio::append(&mut self.out, self.ino, name, mode, data);
    }

    /// Create the directories leading to `path` (and `path` itself if
    /// `whole`) that are not there yet.
    fn parents(&mut self, path: &str, whole: bool) {
        let parts: Vec<&str> = path.split('/').collect();
        let n = if whole { parts.len() } else { parts.len() - 1 };
        for i in 1..=n {
            let dir = parts[..i].join("/");
            if !dir.is_empty() && !self.dirs.contains(&dir) {
                self.add(&dir, 0o040755, &[]);
                self.dirs.push(dir);
            }
        }
    }
}

/// Build a `newc` cpio archive. Parent directories are created as needed.
pub fn build_initramfs(entries: &[Entry], read: &dyn Fn(&str) -> FileData) -> Result<Vec<u8>, String> {
    let mut ar = Archive::default();
    for e in entries {
        match e {
            Entry::Dir(d) => ar.parents(d, true),
            Entry::File(dst, src) => {
                ar.parents(dst, false);
                let (data, exec) = read(src).map_err(|err| format!("{src}: {err}"))?;
                ar.add(dst, if exec { 0o100755 } else { 0o100644 }, &data);
            }
            Entry::Link(dst, target) => {
                ar.parents(dst, false);
                ar.add(dst, 0o120777, target.as_bytes());
            }
            Entry::Text(dst, text) => {
                ar.parents(dst, false);
                ar.add(dst, 0o100644, text.as_bytes());
            }
        }
    }
    cpio::finish(&mut ar.out);
    Ok(ar.out)
}

/// Read a host file and whether it is executable.
pub fn read_host(path: &str) -> FileData {
    let data = std::fs::read(Path::new(path))?;
    let exec = std::fs::metadata(path)?.permissions().mode() & 0o111 != 0;
    Ok((data, exec))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_specifications_parse() {
        assert_eq!(parse_entry("/tmp/"), Ok(Entry::Dir("tmp".into())));
        assert_eq!(parse_entry("/bin/hello=target/hello"), Ok(Entry::File("bin/hello".into(), "target/hello".into())));
        assert_eq!(parse_entry("/sbin/init->../bin/mw"), Ok(Entry::Link("sbin/init".into(), "../bin/mw".into())));
        assert_eq!(parse_entry("/etc/conf:=run=sh\\nx=1\\n"), Ok(Entry::Text("etc/conf".into(), "run=sh\nx=1\n".into())));
        assert!(parse_entry("nonsense").is_err());
    }

    #[test]
    fn archives_hold_the_entries_and_their_parent_directories() {
        let entries = [
            Entry::File("bin/hello".into(), "exe".into()),
            Entry::Link("sbin/init".into(), "../bin/hello".into()),
            Entry::Text("etc/motd".into(), "hi\n".into()),
            Entry::Dir("var/log".into()),
            Entry::File("bin/data".into(), "plain".into()),
        ];
        let read = |p: &str| match p {
            "exe" => Ok((b"\x7fELF".to_vec(), true)),
            "plain" => Ok((b"data".to_vec(), false)),
            _ => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
        };
        let img = build_initramfs(&entries, &read).unwrap();
        let got: Vec<(String, u32, Vec<u8>)> =
            cpio::Archive::new(&img).map(|e| e.unwrap()).map(|e| (String::from_utf8_lossy(e.name).into_owned(), e.mode, e.data.to_vec())).collect();
        let names: Vec<&str> = got.iter().map(|e| e.0.as_str()).collect();
        assert_eq!(names, ["bin", "bin/hello", "sbin", "sbin/init", "etc", "etc/motd", "var", "var/log", "bin/data"]);
        assert_eq!(got[1], ("bin/hello".into(), 0o100755, b"\x7fELF".to_vec()));
        assert_eq!(got[3], ("sbin/init".into(), 0o120777, b"../bin/hello".to_vec()));
        assert_eq!(got[8].1, 0o100644);
        let missing = build_initramfs(&[Entry::File("x".into(), "nope".into())], &read);
        assert!(missing.unwrap_err().starts_with("nope:"));
    }

    #[test]
    fn host_files_report_their_executable_bit() {
        let dir = std::env::temp_dir().join(format!("mos-xtask-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("f");
        std::fs::write(&f, b"x").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_host(f.to_str().unwrap()).unwrap(), (b"x".to_vec(), false));
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(read_host(f.to_str().unwrap()).unwrap().1);
        assert!(read_host(dir.join("missing").to_str().unwrap()).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
