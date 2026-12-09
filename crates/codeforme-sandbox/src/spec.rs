//! What the helper is asked to run, as data.
//!
//! The spec travels over the helper's standard input as JSON, never through its command
//! line: the command, the paths and the flags are chosen by the model or by files it can
//! write, and an argument list can be parsed as options (the lesson of Flatpak's
//! `--command` injection). The helper's only argument is [`crate::HELPER_ARG`].

use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// Largest spec the helper reads: a command line is bounded by the kernel's argument limit,
/// so this is generous, and it keeps a runaway writer from filling memory.
pub const MAX_SPEC_BYTES: u64 = 16 * 1024 * 1024;

/// A path or argument, which on Linux is any bytes but NUL and so not always UTF-8.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsBytes(Vec<u8>);

impl OsBytes {
    pub fn as_os_str(&self) -> &OsStr {
        OsStr::from_bytes(&self.0)
    }

    pub fn to_path_buf(&self) -> PathBuf {
        PathBuf::from(self.as_os_str())
    }

    pub fn to_os_string(&self) -> OsString {
        OsString::from_vec(self.0.clone())
    }
}

impl From<&OsStr> for OsBytes {
    fn from(s: &OsStr) -> OsBytes {
        OsBytes(s.as_bytes().to_vec())
    }
}

impl From<&Path> for OsBytes {
    fn from(p: &Path) -> OsBytes {
        OsBytes::from(p.as_os_str())
    }
}

/// One command to run in the sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spec {
    /// Program to execute, looked up on `PATH` unless it contains a slash.
    pub program: OsBytes,
    pub args: Vec<OsBytes>,
    /// Directory the program starts in; inside the workspace.
    pub cwd: OsBytes,
    /// The one place that is writable (apart from `/tmp` and `write_paths`). Absolute, and
    /// without symbolic links in any component.
    pub workspace: OsBytes,
    /// Extra directories mounted read-write, absolute and without symbolic links.
    pub write_paths: Vec<OsBytes>,
    /// Paths covered with an empty read-only directory or an empty file.
    pub hide_paths: Vec<OsBytes>,
    /// False gives the command an empty network namespace with only loopback up.
    pub network: bool,
    /// Apply a Landlock ruleset (if the kernel has one) on top of the mounts.
    pub landlock: bool,
    /// Only prove that namespaces and mounts work here, then exit with status 0.
    #[serde(default)]
    pub probe: bool,
}

impl Spec {
    pub fn new(program: &OsStr, args: &[OsString], cwd: &Path, workspace: &Path) -> Spec {
        Spec {
            program: program.into(),
            args: args.iter().map(|a| OsBytes::from(a.as_os_str())).collect(),
            cwd: cwd.into(),
            workspace: workspace.into(),
            write_paths: Vec::new(),
            hide_paths: Vec::new(),
            network: true,
            landlock: true,
            probe: false,
        }
    }

    /// The spec of the probe: nothing runs, only the namespace set-up.
    pub fn probe() -> Spec {
        Spec {
            probe: true,
            ..Spec::new(OsStr::new("true"), &[], Path::new("/"), Path::new("/"))
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a spec always serializes")
    }

    /// Read a spec until end of input, refusing more than [`MAX_SPEC_BYTES`].
    pub fn read_from(r: impl Read) -> Result<Spec, String> {
        let mut buf = Vec::new();
        r.take(MAX_SPEC_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("cannot read the sandbox request: {e}"))?;
        if buf.len() as u64 > MAX_SPEC_BYTES {
            return Err("the sandbox request is too large".into());
        }
        let spec: Spec = serde_json::from_slice(&buf)
            .map_err(|e| format!("the sandbox request is malformed: {e}"))?;
        spec.validate()?;
        Ok(spec)
    }

    /// Reject what the helper must not act on.
    pub fn validate(&self) -> Result<(), String> {
        if self.program.0.is_empty() {
            return Err("the sandbox request names no program".into());
        }
        let absolute = |what: &str, p: &OsBytes| {
            if p.as_os_str().as_bytes().first() == Some(&b'/') {
                Ok(())
            } else {
                Err(format!(
                    "{what} {} is not an absolute path",
                    p.to_path_buf().display()
                ))
            }
        };
        absolute("the workspace", &self.workspace)?;
        absolute("the working directory", &self.cwd)?;
        for p in &self.write_paths {
            absolute("the writable path", p)?;
        }
        for p in &self.hide_paths {
            absolute("the hidden path", p)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Spec {
        let mut s = Spec::new(
            OsStr::new("bash"),
            &[OsString::from("-c"), OsString::from("echo --help; echo $1")],
            Path::new("/work/proj/sub"),
            Path::new("/work/proj"),
        );
        s.write_paths = vec![Path::new("/home/u/.cargo").into()];
        s.hide_paths = vec![Path::new("/home/u/.ssh").into()];
        s.network = false;
        s
    }

    #[test]
    fn a_spec_survives_serialization() {
        let s = sample();
        assert_eq!(Spec::read_from(s.to_bytes().as_slice()).unwrap(), s);
    }

    #[test]
    fn non_utf8_paths_and_option_lookalikes_survive() {
        let mut s = sample();
        let odd = OsString::from_vec(vec![b'/', b'a', 0xff, 0xfe]);
        s.write_paths.push(OsBytes::from(odd.as_os_str()));
        s.args.push(OsBytes::from(OsStr::new("--use-the-network")));
        let back = Spec::read_from(s.to_bytes().as_slice()).unwrap();
        assert_eq!(back.write_paths[1].to_os_string(), odd);
        assert_eq!(back, s);
    }

    #[test]
    fn a_malformed_or_oversized_request_is_refused() {
        let err = Spec::read_from(&b"{not json"[..]).unwrap_err();
        assert!(err.contains("malformed"), "{err}");
        let big = std::io::repeat(b' ').take(MAX_SPEC_BYTES + 10);
        let err = Spec::read_from(big).unwrap_err();
        assert!(err.contains("too large"), "{err}");
    }

    #[test]
    fn relative_paths_and_empty_programs_are_refused() {
        let mut s = sample();
        s.workspace = Path::new("proj").into();
        assert!(s.validate().unwrap_err().contains("not an absolute path"));
        let mut s = sample();
        s.hide_paths = vec![Path::new(".ssh").into()];
        assert!(s.validate().unwrap_err().contains("hidden path"));
        let mut s = sample();
        s.program = OsStr::new("").into();
        assert!(s.validate().unwrap_err().contains("no program"));
    }
}
