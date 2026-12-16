//! What the helper is asked to run, as data.
//!
//! The spec travels to the helper as JSON, on its standard input or (for a command that
//! keeps its own standard input) on [`crate::SPEC_FD`], never through its command line: the
//! command, the paths and the flags are chosen by the model or by files it can write, and an
//! argument list can be parsed as options (the lesson of Flatpak's `--command` injection).
//! The helper's only argument says which of the two it is: [`crate::HELPER_ARG`] or
//! [`crate::HELPER_FD_ARG`].

use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// Largest spec the helper reads: a command line is bounded by the kernel's argument limit,
/// so this is generous, and it keeps a runaway writer from filling memory.
pub const MAX_SPEC_BYTES: u64 = 16 * 1024 * 1024;

/// Size of the private `/tmp` unless configured. Builds write big temporary files, but the
/// tmpfs counts against memory as it fills (and may be swapped), so it is not unbounded.
pub const DEFAULT_TMP_SIZE: &str = "1G";

/// Check a tmpfs size: digits, then optionally `k`, `m` or `g` (case does not matter).
pub fn parse_tmp_size(text: &str) -> Result<String, String> {
    let digits = text.trim_end_matches(['k', 'K', 'm', 'M', 'g', 'G']);
    let suffix_len = text.len() - digits.len();
    if digits.is_empty()
        || suffix_len > 1
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || digits.bytes().all(|b| b == b'0')
    {
        return Err(format!(
            "{text:?} is not a size: use a number with an optional k, m or g (for example \"512m\" or \"2G\")"
        ));
    }
    Ok(text.to_string())
}

fn default_tmp_size() -> String {
    DEFAULT_TMP_SIZE.to_string()
}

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

/// A real path to bind back at the place a link to it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExposeAs {
    pub source: OsBytes,
    pub at: OsBytes,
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
    /// Paths inside a hidden directory that stay visible: each is bound back from the host
    /// over the empty cover, by descriptor and without following symbolic links. Absolute.
    #[serde(default)]
    pub expose_paths: Vec<OsBytes>,
    /// Paths that come back below a hidden one under another name: `source`, a real path
    /// without symbolic links, is bound at `at`, where a link used to lead to it (the agent's
    /// own directories may be reached through a link). `at` is only made inside the empty
    /// cover of the hidden directory, never on the host.
    #[serde(default)]
    pub expose_as: Vec<ExposeAs>,
    /// Those of `expose_paths` (and the `at` of `expose_as`) that come back read-only. The
    /// others come back as they are on the host, which is writable where the host is: an
    /// exposed path is bound from the host's own mount, not from the read-only view the rest
    /// of the sandbox has.
    #[serde(default)]
    pub expose_read_only: Vec<OsBytes>,
    /// False gives the command an empty network namespace with only loopback up.
    pub network: bool,
    /// Apply a Landlock ruleset (if the kernel has one) on top of the mounts.
    pub landlock: bool,
    /// Leave the workspace's `.git` writable instead of binding it read-only.
    #[serde(default)]
    pub git_writable: bool,
    /// Size of the private `/tmp` (see [`parse_tmp_size`]).
    #[serde(default = "default_tmp_size")]
    pub tmp_size: String,
    /// Only prove that namespaces and mounts work here, then exit with status 0.
    #[serde(default)]
    pub probe: bool,
    /// The command is the agent itself, not something it runs: it keeps the caller's
    /// terminal and its place in the terminal's process group, gets the signals the
    /// terminal does not already deliver, is told it is confined (see
    /// [`crate::CONFINED_ENV`]) and gets only the scope of Landlock, not its file rules (a
    /// Landlock domain forbids the mount changes that the shell sandbox it starts needs).
    /// The request must come on [`crate::SPEC_FD`] and the network must stay on.
    #[serde(default)]
    pub agent: bool,
    /// For an agent: a token made for this launch alone, which init leaves in the sandbox
    /// ([`crate::AGENT_TOKEN_FILE`]) and in the agent's environment, so that the agent can
    /// tell the sandbox it was started in from a leftover marker (see
    /// [`crate::agent::verify_token`]). Hexadecimal; the wrapper makes it.
    #[serde(default)]
    pub agent_token: String,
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
            expose_paths: Vec::new(),
            expose_as: Vec::new(),
            expose_read_only: Vec::new(),
            network: true,
            landlock: true,
            git_writable: false,
            tmp_size: default_tmp_size(),
            probe: false,
            agent: false,
            agent_token: String::new(),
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
        for p in &self.expose_paths {
            absolute("the exposed path", p)?;
        }
        for e in &self.expose_as {
            absolute("the exposed source", &e.source)?;
            absolute("the exposed path", &e.at)?;
        }
        for p in &self.expose_read_only {
            absolute("the read-only exposed path", p)?;
        }
        parse_tmp_size(&self.tmp_size)?;
        if self.agent
            && (self.agent_token.is_empty()
                || !self.agent_token.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err("the agent request has no valid token".into());
        }
        if self.agent && !self.network {
            return Err(
                "the agent needs the network (its provider and web tools): sandbox_network = false is for the commands it runs".into(),
            );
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
    fn tmp_sizes_are_checked() {
        for ok in ["1G", "512m", "4096", "2k", "10g"] {
            assert_eq!(parse_tmp_size(ok).as_deref(), Ok(ok));
        }
        for bad in [
            "",
            "G",
            "0",
            "0m",
            "1T",
            "1gb",
            "-1",
            "1 G",
            "50%",
            "1.5G",
            "1G,mode=0",
        ] {
            assert!(parse_tmp_size(bad).is_err(), "{bad:?}");
        }
        let mut s = sample();
        s.tmp_size = "lots".into();
        assert!(s.validate().unwrap_err().contains("not a size"));
        assert_eq!(sample().tmp_size, DEFAULT_TMP_SIZE);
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

    #[test]
    fn an_agent_keeps_the_network() {
        let mut s = sample();
        s.agent = true;
        s.agent_token = "ab12".into();
        assert!(s.validate().unwrap_err().contains("needs the network"));
        s.network = true;
        s.agent_token = "x y".into();
        assert!(s.validate().unwrap_err().contains("token"));
        s.agent_token = "ab12".into();
        assert_eq!(s.validate(), Ok(()));
        assert!(!Spec::probe().agent);
    }
}
