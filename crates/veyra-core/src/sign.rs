//! Signing and verifying commits and tags, with Git's configuration (`gpg.format`,
//! `user.signingKey`, `gpg.ssh.allowedSignersFile`, `gpg.program`, …) and Git's external
//! programs (`gpg`, `gpgsm`, `ssh-keygen`), via gitoxide.

use anyhow::{Context, Result, anyhow, bail};
use gix::ObjectId;
use gix::bstr::ByteSlice;

use crate::Repo;

/// How to treat signing for one new commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SignMode {
    /// Follow `commit.gpgSign`.
    #[default]
    Config,
    Always,
    Never,
}

/// The result of verifying one object's signature.
#[derive(Debug, Clone)]
pub struct Verification {
    pub id: ObjectId,
    /// `None` when the object isn't signed.
    pub outcome: Option<VerifyOutcome>,
}

#[derive(Debug, Clone)]
pub struct VerifyOutcome {
    /// `openpgp`, `x509` or `ssh`.
    pub format: String,
    pub valid: bool,
    /// `good`, `bad`, `expired`, …
    pub status: String,
    pub trust: String,
    pub signer: Option<String>,
    pub key: Option<String>,
    /// The fingerprint of the key, and of the main key if it is a subkey.
    pub fingerprint: Option<String>,
    pub primary_fingerprint: Option<String>,
    /// The verifier's human-readable output.
    pub output: String,
}

impl VerifyOutcome {
    /// The letter that `%G?` stands for in a format: `G` for a good signature, `U` for one of somebody unknown, `B` for a bad one, `X` for
    /// one that has expired, `Y` or `R` for one with a key that has expired or was revoked, and `E` if it can't be checked.
    pub fn letter(&self) -> char {
        match self.status.as_str() {
            "good" if matches!(self.trust.as_str(), "undefined" | "never") => 'U',
            "good" => 'G',
            "bad" => 'B',
            "expired" => 'X',
            "expiredkey" => 'Y',
            "revokedkey" => 'R',
            _ => 'E',
        }
    }
}

fn to_outcome(o: gix::commit::verify::Outcome) -> VerifyOutcome {
    let mut output = o.output.to_str_lossy().trim().to_owned();
    // `ssh-keygen` says that in another run, whose output isn't here: the signature is good, but nobody knows whose it is.
    let is_good_ssh = o.format == gix::objs::signature::Format::Ssh && format!("{:?}", o.status) == "Good";
    if is_good_ssh && o.signer.is_none() {
        output += "\nNo principal matched.";
    }
    VerifyOutcome {
        format: format!("{:?}", o.format).to_lowercase(),
        valid: o.is_valid(),
        status: format!("{:?}", o.status).to_lowercase(),
        trust: format!("{:?}", o.trust_level).to_lowercase(),
        signer: o.signer.map(|s| s.to_str_lossy().into_owned()),
        key: o.key.map(|s| s.to_str_lossy().into_owned()),
        fingerprint: o.fingerprint.map(|s| s.to_str_lossy().into_owned()),
        primary_fingerprint: o.primary_key_fingerprint.map(|s| s.to_str_lossy().into_owned()),
        output,
    }
}

impl Repo {
    /// Whether new commits should be signed under `mode`.
    pub fn should_sign(&self, mode: SignMode) -> bool {
        match mode {
            SignMode::Always => true,
            SignMode::Never => false,
            SignMode::Config => self.config_bool("commit.gpgSign").unwrap_or(false),
        }
    }

    /// Write a commit object, signing it first when `sign` is set.
    pub fn write_commit_object(&self, commit: gix::objs::Commit, sign: bool) -> Result<ObjectId> {
        let commit = if sign {
            let options = self.git.commit_signing_options().map_err(|e| anyhow!("cannot sign: {e}"))?;
            commit.sign(options).map_err(|e| anyhow!("signing the commit failed: {e}"))?
        } else {
            commit
        };
        Ok(self.git.write_object(&commit)?.detach())
    }

    /// Create an annotated tag object, optionally signed, and point `refs/tags/<name>` at it.
    pub fn create_tag(&self, name: &str, target: ObjectId, message: &str, sign: bool, force: bool) -> Result<ObjectId> {
        let tagger = self.git.committer().context("no tagger identity")??.to_owned()?;
        let kind = self.git.find_object(target)?.kind;
        let mut tag = gix::objs::Tag {
            target,
            target_kind: kind,
            name: name.into(),
            tagger: Some(tagger),
            message: encoder_message(message, sign).into(),
            signature: None,
        };
        if sign {
            let options = self.git.commit_signing_options().map_err(|e| anyhow!("cannot sign: {e}"))?;
            tag = tag.sign(options).map_err(|e| anyhow!("signing the tag failed: {e}"))?;
        }
        let id = self.git.write_object(&tag)?.detach();
        let full = crate::refs::tag_full_name(name)?;
        let expected = if force { None } else { Some(None) };
        self.set_ref(&full, id, expected, "tag")?;
        Ok(id)
    }

    /// Verify a commit's signature.
    pub fn verify_commit(&self, id: ObjectId) -> Result<Verification> {
        let commit = self.git.find_commit(id).with_context(|| format!("{id} is not a commit"))?;
        let outcome = commit.verify_signature().map_err(|e| anyhow!("could not verify {}: {e}", crate::short(&id)))?;
        Ok(Verification { id, outcome: outcome.map(to_outcome) })
    }

    /// Verify an annotated tag's signature.
    pub fn verify_tag(&self, id: ObjectId) -> Result<Verification> {
        use gix::objs::signature::verify::Options;
        let object = self.git.find_object(id)?;
        if object.kind != gix::objs::Kind::Tag {
            bail!("{} is a lightweight tag (not a tag object), so it can't carry a signature", crate::short(&id));
        }
        let data = object.data.clone();
        let Some((signature, signed)) = gix::objs::TagRefIter::signature(&data) else {
            return Ok(Verification { id, outcome: None });
        };
        let signature = signature.data.as_bstr().to_owned();
        let format = gix::objs::signature::Format::from_signature(signature.as_ref())
            .ok_or_else(|| anyhow!("unsupported signature format on tag {}", crate::short(&id)))?;
        let config = self.git.config_snapshot();
        let program = |key: &str, default: &str| -> std::ffi::OsString {
            config.string(key).map(|v| v.to_str_lossy().into_owned()).unwrap_or_else(|| default.to_owned()).into()
        };
        let options = match format {
            gix::objs::signature::Format::OpenPgp => Options::OpenPgp {
                program: program("gpg.program", "gpg"),
                program_arguments: Vec::new(),
                environment: Vec::new(),
                minimum_trust: Default::default(),
            },
            gix::objs::signature::Format::X509 => Options::X509 {
                program: program("gpg.x509.program", "gpgsm"),
                program_arguments: Vec::new(),
                environment: Vec::new(),
                minimum_trust: Default::default(),
            },
            gix::objs::signature::Format::Ssh => {
                let allowed = config
                    .string("gpg.ssh.allowedSignersFile")
                    .map(|p| std::path::PathBuf::from(expand_home(&p.to_str_lossy())))
                    .context("gpg.ssh.allowedSignersFile must be configured to verify SSH signatures")?;
                let tagged = gix::objs::TagRef::from_bytes(&data, self.object_hash())?
                    .tagger()?
                    .map(|t| t.time())
                    .transpose()?
                    .unwrap_or_else(gix::date::Time::now_utc);
                Options::Ssh {
                    program: program("gpg.ssh.program", "ssh-keygen"),
                    program_arguments: Vec::new(),
                    environment: Vec::new(),
                    allowed_signers: allowed,
                    revocation_file: None,
                    verify_time: tagged,
                    minimum_trust: Default::default(),
                }
            }
        };
        let outcome =
            signed.verify(signature.as_ref(), options).map_err(|e| anyhow!("could not verify the tag: {e}"))?;
        Ok(Verification { id, outcome: Some(to_outcome(outcome)) })
    }
}

/// The `message` to give gitoxide's tag encoder so that the tag object it writes has Git's
/// layout for the message `body`: the header, one blank line, `body`, then (when signed) the
/// signature straight after it. Git's message clean-up ends a non-empty body with a newline;
/// a signed body that lacks one gets it, so that the signature starts on a line of its own
/// (without one, Git's signature runs on from the last line and the tag can't be verified).
///
/// The encoder writes the blank line only for a message that isn't all newlines, and puts a
/// newline of its own between the message and the signature (signing the message with that
/// newline after it). So we work out the bytes the encoder must write after the header (`want`),
/// leaving the signed tag's last newline for the encoder to add, and pass them on without their
/// leading blank line, or whole if the rest is all newlines (the encoder then adds no blank line).
fn encoder_message(body: &str, signed: bool) -> String {
    let mut want = format!("\n{body}");
    if signed && want.ends_with('\n') {
        want.pop();
    }
    match want.strip_prefix('\n') {
        Some(rest) if !rest.bytes().all(|b| b == b'\n') => rest.to_owned(),
        _ => want,
    }
}

fn expand_home(path: &str) -> String {
    match path.strip_prefix("~/") {
        Some(rest) => std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .map(|h| format!("{h}/{rest}"))
            .unwrap_or_else(|_| path.to_owned()),
        None => path.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use gix::objs::WriteTo;

    use super::{VerifyOutcome, encoder_message};

    #[test]
    fn each_result_has_gits_letter() {
        for (status, trust, letter) in [
            ("good", "ultimate", 'G'),
            ("good", "marginal", 'G'),
            ("good", "undefined", 'U'),
            ("bad", "undefined", 'B'),
            ("expired", "fully", 'X'),
            ("expiredkey", "fully", 'Y'),
            ("revokedkey", "fully", 'R'),
            ("error", "undefined", 'E'),
            ("unknown", "undefined", 'E'),
        ] {
            let outcome = VerifyOutcome {
                format: "ssh".into(),
                valid: false,
                status: status.into(),
                trust: trust.into(),
                signer: None,
                key: None,
                fingerprint: None,
                primary_fingerprint: None,
                output: String::new(),
            };
            assert_eq!(outcome.letter(), letter, "{status} {trust}");
        }
    }

    const HEADER: &str = "object 0000000000000000000000000000000000000000\ntype commit\ntag t\n";

    /// The object gitoxide writes for `body`, and the payload it signs (with a stand-in
    /// signature `SIG`).
    fn encoded(body: &str, signed: bool) -> (String, String) {
        let mut tag = gix::objs::Tag {
            target: gix::ObjectId::null(gix::hash::Kind::Sha1),
            target_kind: gix::objs::Kind::Commit,
            name: "t".into(),
            tagger: None,
            message: encoder_message(body, signed).into(),
            signature: None,
        };
        let mut payload = Vec::new();
        tag.write_to(&mut payload).unwrap();
        // What `gix::objs::Tag::sign` hands the signer.
        payload.push(b'\n');
        if signed {
            tag.signature = Some("-----BEGIN SSH SIGNATURE-----\nSIG\n-----END SSH SIGNATURE-----\n".into());
        }
        let mut object = Vec::new();
        tag.write_to(&mut object).unwrap();
        (String::from_utf8(object).unwrap(), String::from_utf8(payload).unwrap())
    }

    #[test]
    fn signed_tag_has_no_blank_line_before_its_signature() {
        let sig = "-----BEGIN SSH SIGNATURE-----\nSIG\n-----END SSH SIGNATURE-----\n";
        // (cleaned-up body, what Git stores after the header's blank line)
        for body in ["one line\n", "subject\n\nbody\n", "a\n\n\nb\n", "\n\n", ""] {
            let (object, payload) = encoded(body, true);
            assert_eq!(object, format!("{HEADER}\n{body}{sig}"), "{body:?}");
            // Git signs everything before the signature.
            assert_eq!(payload, format!("{HEADER}\n{body}"), "{body:?}");
        }
        // A body without its final newline gets one, so the signature starts on its own line.
        assert_eq!(encoded("no newline", true).0, format!("{HEADER}\nno newline\n{sig}"));
    }

    #[test]
    fn unsigned_tag_keeps_the_body_as_given() {
        for body in ["one line\n", "subject\n\nbody\n", "\n\n", "", "no newline"] {
            assert_eq!(encoded(body, false).0, format!("{HEADER}\n{body}"), "{body:?}");
        }
    }
}
