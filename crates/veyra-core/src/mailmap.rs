//! Names and addresses as `.mailmap` corrects them.
//!
//! The lines are read by `gix`, but looked up here: its lookup takes a type that the versions of its crates don't agree on, so
//! Veyra could only be built with the exact versions of `Cargo.lock`. It also changes the case of addresses, which Git doesn't.

use std::collections::HashMap;

use gix::bstr::{BStr, BString, ByteSlice};
use gix::mailmap::Entry;

use crate::repo::Repo;

/// What a line puts in place of a name, of an address, or of both.
#[derive(Debug, Default)]
struct Change {
    name: Option<BString>,
    email: Option<BString>,
}

/// The lines for one address.
#[derive(Debug, Default)]
struct Address {
    /// For everybody with this address who isn't in `by_name`.
    any: Change,
    by_name: HashMap<Vec<u8>, Change>,
}

/// The lines of `.mailmap`, and of the files that settings name. Upper and lower case don't count when one is looked for.
#[derive(Debug, Default)]
pub struct Mailmap {
    addresses: HashMap<Vec<u8>, Address>,
}

impl Mailmap {
    fn new<'a>(lines: impl IntoIterator<Item = Entry<'a>>) -> Mailmap {
        let mut addresses: HashMap<Vec<u8>, Address> = HashMap::new();
        for line in lines {
            let change = Change { name: line.new_name().map(Into::into), email: line.new_email().map(Into::into) };
            let address = addresses.entry(line.old_email().to_ascii_lowercase()).or_default();
            match line.old_name() {
                Some(name) => _ = address.by_name.insert(name.to_ascii_lowercase(), change),
                None => address.any = change,
            }
        }
        Mailmap { addresses }
    }

    /// The name and the address to show for a person.
    pub fn person<'a>(&'a self, name: &'a BStr, email: &'a BStr) -> (&'a BStr, &'a BStr) {
        let Some(address) = self.addresses.get(&email.to_ascii_lowercase()) else { return (name, email) };
        let change = address.by_name.get(&name.to_ascii_lowercase()).unwrap_or(&address.any);
        let or = |new: &'a Option<BString>, old| new.as_ref().map_or(old, |new| new.as_bstr());
        (or(&change.name, name), or(&change.email, email))
    }
}

impl Repo {
    /// Without those lines that can't be read, as in Git.
    pub fn mailmap(&self) -> Mailmap {
        Mailmap::new(self.git().open_mailmap().iter())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_person_is_found_by_address_and_name() {
        let text = b"New <a@x>\n<b@new> <B@x>\nCarl C <c@new> CARL <c@X>\nD <d@x>\nD E <d@new> e <d@x>\n";
        let snapshot = gix::mailmap::Snapshot::from_bytes(text);
        let mailmap = Mailmap::new(snapshot.iter());
        for (name, email, expected) in [
            ("Old", "A@x", ("New", "A@x")),
            ("Bob", "b@x", ("Bob", "b@new")),
            ("carl", "C@x", ("Carl C", "c@new")),
            ("Other", "C@x", ("Other", "C@x")),
            ("E", "d@x", ("D E", "d@new")),
            ("F", "d@x", ("D", "d@x")),
            ("Nobody", "n@x", ("Nobody", "n@x")),
        ] {
            let found = mailmap.person(name.into(), email.into());
            assert_eq!(found, (BStr::new(expected.0), BStr::new(expected.1)), "{name} <{email}>");
        }
    }
}
