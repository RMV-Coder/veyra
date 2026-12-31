//! What is in `.veyra/` counts, or the command stops. It is never passed over because it can't be read.

use super::*;

const RULE: &str =
    "[[rule]]\nid = \"acme\"\ndescription = \"ACME key\"\npattern = \"ACME-[0-9]{6}\"\nconfidence = \"high\"\n";

/// How a file is saved: a name, how it begins, and how the text goes on.
type Encoding = (&'static str, &'static [u8], fn(&str) -> Vec<u8>);

const READ: [Encoding; 4] = [
    ("UTF-8", b"", |text| text.as_bytes().to_vec()),
    ("UTF-8 with a mark", b"\xef\xbb\xbf", |text| text.as_bytes().to_vec()),
    ("UTF-16", b"\xff\xfe", |text| text.encode_utf16().flat_map(u16::to_le_bytes).collect()),
    ("UTF-16, the other way round", b"\xfe\xff", |text| text.encode_utf16().flat_map(u16::to_be_bytes).collect()),
];
const NOT_READ: [Encoding; 3] = [
    ("Latin-1", b"# J\xf6rg\n", |text| text.as_bytes().to_vec()),
    ("half of UTF-16", b"\xff\xfe", |text| [text.as_bytes(), b"\n"].concat()[..text.len() / 2 * 2 + 1].to_vec()),
    ("UTF-16 without a mark", b"", |text| text.encode_utf16().flat_map(u16::to_le_bytes).collect()),
];

impl Env {
    fn save(&self, file: &str, text: &str, (_, mark, encode): Encoding) {
        self.write(file, "");
        std::fs::write(self.repo.join(file), [mark, &encode(text)].concat()).unwrap();
    }

    /// `veyra …` fails, and the message has `said` in it.
    pub(super) fn refuses(&self, args: &[&str], said: &str, case: &str) {
        let out = self.veyra(args).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr).replace('\\', "/");
        assert!(!out.status.success() && err.contains(said), "{case}: {args:?}: {:?}\n{err}", out.status.code());
    }
}

#[test]
fn the_rules_for_secrets_count_or_nothing_is_committed() {
    require_git!();
    let env = Env::new();
    env.commit_file("a", "a\n", "base");
    let head = env.git(&["rev-parse", "HEAD"]);
    env.write("leak", "key = ACME-123456\n");
    env.git(&["add", "leak"]);
    const FILE: &str = ".veyra/secrets.toml";
    for encoding in READ {
        env.save(FILE, RULE, encoding);
        env.refuses(&["commit", "-m", "x"], "commit blocked", encoding.0);
        env.refuses(&["security", "scan", "--staged"], "", encoding.0);
    }
    for encoding in NOT_READ {
        env.save(FILE, RULE, encoding);
        for args in [&["commit", "-m", "x"][..], &["security", "scan"], &["security", "allow", "0123456789abcdef"]] {
            env.refuses(args, FILE, encoding.0);
        }
    }
    env.save(FILE, RULE, NOT_READ[0]);
    env.refuses(&["commit", "-m", "x"], "save it as UTF-8", "Latin-1");
    std::fs::remove_file(env.repo.join(FILE)).unwrap();
    std::fs::create_dir(env.repo.join(FILE)).unwrap();
    env.refuses(&["commit", "-m", "x"], FILE, "a folder");
    assert_eq!(env.git(&["rev-parse", "HEAD"]), head);

    // Where there is none, there are no rules. (Also if `.veyra` is something else.)
    std::fs::remove_dir_all(env.repo.join(".veyra")).unwrap();
    env.ok(&["security", "scan", "--staged"]);
    env.write(".veyra", "a file\n");
    env.ok(&["security", "scan", "--staged"]);
    env.ok(&["intent", "list"]);
    std::fs::remove_file(env.repo.join(".veyra")).unwrap();
    env.ok(&["commit", "-m", "x"]);

    // What `security allow` writes stays readable.
    env.save(FILE, RULE, READ[2]);
    env.ok(&["security", "allow", "0123456789abcdef"]);
    let text = env.read(FILE).unwrap();
    assert!(text.contains("0123456789abcdef") && text.contains("acme"), "{text}");
}

/// A typing mistake in a setting doesn't weaken the check that it is for.
#[test]
fn a_policy_that_means_nothing_stops_the_commit() {
    require_git!();
    let start = Env::new();
    start.commit_file("src/a", "keep_me()\n", "base");
    start.write(".veyra/secrets.toml", RULE);
    start.write("leak", "key = ACME-123456\n");
    start.git(&["add", "."]);
    for (value, is_committed) in [("block", false), (" Block", false), ("warn", true), ("OFF", true)] {
        let env = start.copy();
        env.git(&["config", "veyra.secretsPolicy", value]);
        match is_committed {
            true => drop(env.ok(&["commit", "-m", "x"])),
            false => env.refuses(&["commit", "-m", "x"], "commit blocked", value),
        }
    }
    for key in ["veyra.secretsPolicy", "veyra.intentPolicy"] {
        for value in ["blok", "", "true"] {
            let env = start.copy();
            let head = env.git(&["rev-parse", "HEAD"]);
            env.git(&["config", key, value]);
            env.refuses(&["commit", "--allow-secrets", "-m", "x"], &format!("{key} is '{value}'"), value);
            assert_eq!(env.git(&["rev-parse", "HEAD"]), head);
        }
    }
}

#[test]
fn intents_count_or_the_command_stops() {
    require_git!();
    let start = Env::new();
    start.commit_file("src/a", "keep_me()\n", "base");
    start.ok(&["intent", "create", "--title", "T", "--guard-path", "src/a", "--guard-contains", "keep_me"]);
    let folder = start.repo.join(".veyra/intents");
    let name = std::fs::read_dir(&folder).unwrap().next().unwrap().unwrap().file_name().into_string().unwrap();
    let file = format!(".veyra/intents/{name}");
    let text = start.read(&file).unwrap();
    start.write("src/a", "gone\n");
    start.git(&["config", "veyra.intentPolicy", "block"]);
    for (encodings, said) in [(&READ[..], ""), (&NOT_READ, &name)] {
        for encoding in encodings {
            let env = start.copy();
            env.save(&file, &text, *encoding);
            env.git(&["add", "."]);
            env.refuses(&["intent", "verify"], said, encoding.0);
            env.refuses(&["intent", "verify", "--staged"], said, encoding.0);
            env.refuses(&["commit", "-m", "x"], if said.is_empty() { "commit blocked" } else { said }, encoding.0);
            env.git(&["commit", "-qm", "x"]);
            env.refuses(&["intent", "verify", "--rev", "HEAD"], said, encoding.0);
        }
    }
    let env = start.copy();
    std::fs::remove_dir_all(env.repo.join(".veyra/intents")).unwrap();
    env.ok(&["intent", "verify"]);
    env.write(".veyra/intents", "a file\n");
    env.refuses(&["intent", "verify"], ".veyra/intents", "a file");
}

#[test]
fn analyzers_and_scopes_count_or_the_command_stops() {
    require_git!();
    let env = Env::new();
    env.commit_file("src/a", "a\n", "base");
    env.commit_file("docs/b", "b\n", "docs");
    let analyzers = "[[rule]]\nid = \"no-foo\"\npaths = [\"src/**\"]\npattern = \"foo\"\nmessage = \"no foo\"\nseverity = \"high\"\n";
    env.write("src/a", "foo\n");
    for encoding in READ {
        env.save(".veyra/analyzers.toml", analyzers, encoding);
        let out = env.ok(&["analyze"]);
        assert!(out.contains("no foo"), "{}: {out}", encoding.0);
    }
    for encoding in NOT_READ {
        env.save(".veyra/analyzers.toml", analyzers, encoding);
        env.refuses(&["analyze"], ".veyra/analyzers.toml", encoding.0);
    }
    std::fs::remove_file(env.repo.join(".veyra/analyzers.toml")).unwrap();
    env.git(&["checkout", "-q", "."]);

    let url = env.repo.to_str().unwrap().to_owned();
    for (i, encoding) in READ.into_iter().chain(NOT_READ).enumerate() {
        env.save(".veyra/scopes.toml", "[scope.docs]\npaths = [\"docs\"]\n", encoding);
        env.git(&["add", ".veyra"]);
        env.git(&["commit", "-qm", "scopes"]);
        for filter in [&[][..], &["--filter=blob:none"]] {
            let dir = env.home.join(format!("clone-{i}-{}", filter.len()));
            let args = [&["clone", "--scope", "docs", &url, dir.to_str().unwrap()], filter].concat();
            if i < READ.len() {
                env.ok(&args);
                assert!(dir.join("docs/b").exists() && !dir.join("src").exists(), "{}", encoding.0);
            } else {
                env.refuses(&args, ".veyra/scopes.toml", encoding.0);
            }
        }
        if i < READ.len() {
            env.ok(&["sparse", "set", "--scope", "docs"]);
            env.ok(&["sparse", "disable"]);
        } else {
            env.refuses(&["sparse", "set", "--scope", "docs"], ".veyra/scopes.toml", encoding.0);
        }
    }
}
