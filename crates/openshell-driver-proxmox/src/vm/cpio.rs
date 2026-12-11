//! Minimal writer for the `newc` cpio format the kernel unpacks as an
//! initramfs. Only regular files and directories are needed.

use std::io::{self, Write};

const MAGIC: &str = "070701";

/// An in-memory cpio archive.
#[derive(Default)]
pub struct Cpio {
    bytes: Vec<u8>,
    inode: u32,
}

impl Cpio {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn directory(&mut self, path: &str, mode: u32) -> io::Result<()> {
        self.entry(path, 0o040_000 | mode, &[])
    }

    pub fn file(&mut self, path: &str, mode: u32, contents: &[u8]) -> io::Result<()> {
        self.entry(path, 0o100_000 | mode, contents)
    }

    /// Append the trailer and return the archive.
    pub fn finish(mut self) -> io::Result<Vec<u8>> {
        self.entry("TRAILER!!!", 0, &[])?;
        Ok(self.bytes)
    }

    fn entry(&mut self, path: &str, mode: u32, contents: &[u8]) -> io::Result<()> {
        let name_size = u32::try_from(path.len() + 1).map_err(io::Error::other)?;
        let file_size = u32::try_from(contents.len()).map_err(io::Error::other)?;
        self.inode += 1;
        // newc header fields, in order: ino, mode, uid, gid, nlink, mtime,
        // filesize, devmajor, devminor, rdevmajor, rdevminor, namesize, check.
        let fields = [
            self.inode, mode, 0, 0, 1, 0, file_size, 0, 0, 0, 0, name_size, 0,
        ];
        write!(self.bytes, "{MAGIC}")?;
        for field in fields {
            write!(self.bytes, "{field:08x}")?;
        }
        self.bytes.extend_from_slice(path.as_bytes());
        self.bytes.push(0);
        self.pad();
        self.bytes.extend_from_slice(contents);
        self.pad();
        Ok(())
    }

    /// Header+name and data are each padded to 4 bytes.
    fn pad(&mut self) {
        while !self.bytes.len().is_multiple_of(4) {
            self.bytes.push(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_newc_entries_that_cpio_can_list() {
        let mut archive = Cpio::new();
        archive.directory("lib", 0o755).unwrap();
        archive.file("init", 0o755, b"#!binary").unwrap();
        let bytes = archive.finish().unwrap();

        assert!(bytes.starts_with(b"070701"));
        assert_eq!(bytes.len() % 4, 0);
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("init\0"));
        assert!(text.contains("TRAILER!!!"));

        // Cross-check with the system cpio when it is installed.
        let Ok(mut child) = std::process::Command::new("cpio")
            .args(["-t", "--quiet"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
        else {
            return;
        };
        child.stdin.take().unwrap().write_all(&bytes).unwrap();
        let listing = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
        assert_eq!(listing.lines().collect::<Vec<_>>(), ["lib", "init"]);
    }
}
