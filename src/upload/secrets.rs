//! Takes out of a text what only the user may know: keys, and deletion links.
//!
//! A host can send everything back that it was sent, and an encoder writes it in another way.
//! So a text is also read without the escapes of JSON, of addresses, and of web pages.

use std::ops::Range;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::Url;
use serde_json::Value;

use super::UploadTarget;

/// Stands for what was taken out.
const HIDDEN: &str = "(hidden)";
/// Shorter parts of an address are no secrets, but words that occur everywhere.
const SHORTEST_PARAMETER: usize = 6;
/// An answer can have been written into another one, like JSON into JSON.
const ENCODINGS: usize = 2;
/// The letters that a web page writes with a name.
const ENTITIES: [(&str, char); 5] = [
    ("amp", '&'),
    ("lt", '<'),
    ("gt", '>'),
    ("quot", '"'),
    ("apos", '\''),
];

impl UploadTarget {
    /// Take out of a text what only the user may know.
    pub(super) fn without_secrets(&self, text: &str) -> String {
        without(text, [deletion_links(text), self.keys_in(text)].concat())
    }

    /// Take only the keys out of an answer that went through [`hide_deletions`].
    pub(super) fn without_keys(&self, text: &str) -> String {
        without(text, self.keys_in(text))
    }

    /// The places of everything that identifies the user.
    fn keys_in(&self, text: &str) -> Vec<Range<usize>> {
        let mut secrets = self
            .secrets()
            .iter()
            .map(|secret| Reading::of(secret))
            .collect::<Vec<_>>();
        let mut reading = Reading::of(text);
        let mut places = Vec::new();

        for encoding in 0..=ENCODINGS {
            if encoding > 0 {
                reading = reading.decoded();
                // A part of the secret itself can look like an escape.
                secrets.extend(secrets.iter().map(Reading::decoded).collect::<Vec<_>>());
            }

            places.extend(secrets.iter().flat_map(|secret| reading.places_of(secret)));
        }

        places
    }

    /// Everything that identifies the user, in every form in which it is sent.
    fn secrets(&self) -> Vec<String> {
        let headers = self.kind.headers(self).unwrap_or_default();
        let headers = headers
            .values()
            .filter(|value| value.is_sensitive())
            .filter_map(|value| value.to_str().ok());
        let address = Url::parse(self.custom_url.trim()).ok();
        let password = address.as_ref().and_then(Url::password);
        let login = address.as_ref().map_or_default(login);
        let parameters = address
            .iter()
            .flat_map(Url::query_pairs)
            // A key can also stand in the address without a name.
            .map(|(name, value)| if value.is_empty() { name } else { value }.into_owned())
            .chain(
                address
                    .as_ref()
                    .map(|address| address.username().to_owned()),
            )
            .filter(|value| value.len() >= SHORTEST_PARAMETER);

        headers
            .chain([self.credential.as_str(), self.header_value.as_str()])
            // "Bearer" and "Basic" are no secrets, and the host may repeat only what follows them.
            .flat_map(|value| [value, value.rsplit(' ').next().unwrap_or_default()])
            .chain(password)
            .chain([login.as_str()])
            .map(str::trim)
            .map(ToOwned::to_owned)
            .chain(parameters)
            .filter(|secret| !secret.is_empty())
            .collect()
    }
}

/// Write the address of a server without what can be a key.
///
/// That is the name and the password in front of the host, and the query.
/// An ordinary address stays as it was typed.
#[must_use]
pub fn address_without_secrets(address: &str) -> String {
    let address = address.trim();

    if !address.contains(['@', '?', '#']) {
        return address.to_owned();
    }

    // In an address that is not complete, nobody knows where a key begins.
    let Some(mut address) = Url::parse(address).ok().filter(Url::has_host) else {
        return HIDDEN.to_owned();
    };

    // Both only fail without a host.
    let _ = address.set_username("");
    let _ = address.set_password(None);

    address.set_query(None);
    address.set_fragment(None);
    address.into()
}

/// Hide everything in an answer that deletes something.
///
/// The name of a field tells it, or the words around a link.
pub(super) fn hide_deletions(answer: &mut Value) {
    let mut unread = vec![(answer, false)];

    while let Some((value, deletes)) = unread.pop() {
        match value {
            Value::Array(values) => {
                unread.extend(values.iter_mut().map(|value| (value, deletes)));
            }

            Value::Object(fields) => {
                unread.extend(
                    fields
                        .iter_mut()
                        .map(|(name, value)| (value, deletes || speaks_of_deletion(name))),
                );
            }

            Value::String(_) | Value::Number(_) if deletes => *value = HIDDEN.into(),

            // It can be another answer, or a sentence.
            Value::String(text) => *text = without(text, deletion_links(text)),

            _ => {}
        }
    }
}

/// What the client makes of the name and the password in front of the host.
fn login(address: &Url) -> String {
    let password = address.password().unwrap_or_default();

    if address.username().is_empty() && password.is_empty() {
        return String::new();
    }

    // Only in a query does a plus stand for a space.
    let written = format!("{}:{password}", address.username()).replace('+', "%2B");

    STANDARD.encode(Reading::of(&written).decoded().bytes)
}

/// Hosts call it `deleteLink`, `deletion_url`, `deletehash`, `del_url`, or something like it.
fn speaks_of_deletion(name: &str) -> bool {
    let name = name.to_ascii_lowercase();

    name.contains("delet") || name.contains("remov") || name.starts_with("del_")
}

/// The places of all links in a text that speaks of deleting.
///
/// The words can stand beside the link or in it, and nobody can tell which one is meant.
fn deletion_links(text: &str) -> Vec<Range<usize>> {
    let ends_link = |letter: char| letter.is_whitespace() || "\"'<>".contains(letter);
    let lowercase = text.to_ascii_lowercase();
    let mut end = 0;

    if !lowercase
        .split(|letter: char| !letter.is_alphanumeric() && letter != '_')
        .any(speaks_of_deletion)
    {
        return Vec::new();
    }

    lowercase
        .split_inclusive(ends_link)
        .filter_map(|word| {
            let start = end;

            end += word.len();
            let word = word.trim_end_matches(ends_link);

            Some(start + word.find("http")?..start + word.len())
        })
        .collect()
}

/// The text with a few words in every place that is hidden.
fn without(text: &str, mut hidden: Vec<Range<usize>>) -> String {
    let text = text.as_bytes();
    let mut shown = Vec::with_capacity(text.len());
    let mut end = 0;

    hidden.sort_by_key(|place| place.start);

    for place in hidden {
        // A part of a secret lies within the place of the whole one.
        if place.start >= end {
            shown.extend_from_slice(&text[end..place.start]);
            shown.extend_from_slice(HIDDEN.as_bytes());
        }

        end = end.max(place.end);
    }

    shown.extend_from_slice(&text[end..]);
    String::from_utf8_lossy(&shown).into_owned()
}

/// One way to read a text, and where each byte of it was written.
#[derive(Default)]
struct Reading {
    bytes: Vec<u8>,
    places: Vec<Range<usize>>,
}

impl Reading {
    fn of(text: &str) -> Self {
        Self {
            bytes: text.as_bytes().to_vec(),
            places: (0..text.len()).map(|place| place..place + 1).collect(),
        }
    }

    /// Replace every escape by what it stands for.
    fn decoded(&self) -> Self {
        let mut decoded = Self::default();
        let mut start = 0;

        while let Some(byte) = self.bytes.get(start) {
            let (plain, length) =
                unescaped(&self.bytes[start..]).unwrap_or_else(|| (vec![*byte], 1));
            let end = start + length;
            let place = self.places[start].start..self.places[end - 1].end;

            decoded
                .places
                .resize(decoded.bytes.len() + plain.len(), place);
            decoded.bytes.extend(plain);
            start = end;
        }

        decoded
    }

    /// Where another text occurs in this one.
    fn places_of(&self, other: &Self) -> Vec<Range<usize>> {
        self.bytes
            .windows(other.bytes.len())
            .zip(self.places.windows(other.bytes.len()))
            .filter(|(bytes, _)| *bytes == other.bytes)
            .filter_map(|(_, places)| Some(places.first()?.start..places.last()?.end))
            .collect()
    }
}

/// What the escape at the start stands for, and how long it is.
fn unescaped(text: &[u8]) -> Option<(Vec<u8>, usize)> {
    let hex = |digits: Option<&[u8]>| {
        digits?.iter().try_fold(0, |number, digit| {
            Some(number * 16 + char::from(*digit).to_digit(16)?)
        })
    };
    let (letter, length) = match text {
        [b'%', digits @ ..] => return Some((vec![u8::try_from(hex(digits.get(..2))?).ok()?], 3)),
        [b'\\', b'u', digits @ ..] => (char::from_u32(hex(digits.get(..4))?)?, 6),
        [b'\\', letter @ (b'"' | b'\\' | b'/'), ..] => (char::from(*letter), 2),
        [b'&', ..] => entity(text)?,
        [b'+', ..] => (' ', 1),
        _ => return None,
    };

    Some((letter.to_string().into_bytes(), length))
}

/// The letter that a web page writes with a name or a number.
fn entity(text: &[u8]) -> Option<(char, usize)> {
    const LONGEST: usize = 10;

    let end = text.iter().take(LONGEST).position(|byte| *byte == b';')?;
    let name = str::from_utf8(&text[1..end]).ok()?;
    let letter = if let Some(number) = name.strip_prefix('#') {
        let number = number.strip_prefix(['x', 'X']).map_or_else(
            || number.parse().ok(),
            |digits| u32::from_str_radix(digits, 16).ok(),
        );

        char::from_u32(number?)?
    } else {
        ENTITIES.iter().find(|(known, _)| *known == name)?.1
    };

    Some((letter, end + 1))
}

#[cfg(test)]
mod tests {
    use reqwest::StatusCode;

    use super::*;

    fn told(target: &UploadTarget, answer: &str) -> String {
        let error = target.refused(StatusCode::CONFLICT, answer.as_bytes());

        format!("{error:#}")
    }

    #[test]
    fn a_secret_is_hidden_however_the_host_writes_it() {
        let mut target = UploadTarget {
            custom_url: "https://files.example/up".to_owned(),
            ..UploadTarget::default()
        };

        target
            .authorize_custom_header("Authorization", "Bearer fake/tok+en&7")
            .unwrap();

        for written in [
            "fake/tok+en&7",
            // JSON, also within a text that is JSON itself.
            r"fake\/tok+en&7",
            r"fake\u002Ftok\u002ben\u00267",
            r"fake\\\/tok+en&7",
            // An address.
            "fake%2Ftok%2Ben%267",
            "fake%2ftok%2ben%267",
            "fake%252Ftok%252Ben%25267",
            // A web page.
            "fake&#x2F;tok&#43;en&amp;7",
        ] {
            for answer in [
                format!(r#"{{"message":"No such key: {written}."}}"#),
                format!("No such key: {written}."),
            ] {
                assert_eq!(
                    told(&target, &answer),
                    "the host refused the upload: No such key: (hidden).: \
                     HTTP 409: No such key: (hidden).",
                    "{answer}"
                );
            }
        }

        assert_eq!(
            told(&target, r#"{"code":17,"sent":["Bearer fake\/tok+en&7"]}"#),
            r#"the host refused the upload: HTTP 409: {"code":17,"sent":["(hidden)"]}"#
        );
    }

    #[test]
    fn every_part_of_an_address_that_can_be_a_key_is_hidden() {
        let target = UploadTarget {
            custom_url: "https://fake-user:p%40ss+word@files.example/up?fake-key&page=2".to_owned(),
            ..UploadTarget::default()
        };

        assert_eq!(
            target.without_secrets("fake-user, p@ss+word, p%40ss+word, fake-key, page 2"),
            "(hidden), (hidden), (hidden), (hidden), page 2"
        );
        // This is what the client makes of the first two.
        assert_eq!(
            target.without_secrets("Basic ZmFrZS11c2VyOnBAc3Mrd29yZA=="),
            "Basic (hidden)"
        );
    }

    #[test]
    fn an_address_is_shown_without_what_can_be_a_key() {
        for (address, shown) in [
            (" https://files.example ", "https://files.example"),
            ("files.example/up", "files.example/up"),
            (
                "https://name:fake-password@files.example:8443/up?key=fake#part",
                "https://files.example:8443/up",
            ),
            (
                "https://fake-key@files.example/up",
                "https://files.example/up",
            ),
            ("name:fake-password@files.example/up", "(hidden)"),
            ("https://name:fake/password@files.example", "(hidden)"),
            ("files.example/up?mail=a@files.example&key=fake", "(hidden)"),
        ] {
            assert_eq!(address_without_secrets(address), shown);
        }
    }

    #[test]
    fn a_link_that_deletes_is_left_out() {
        let target = UploadTarget::default();

        for (answer, details) in [
            (
                r#"{"data":{"deleteLink":"https:\/\/files.example\/d\/fake","link":"https://files.example/a"}}"#,
                r#"{"data":{"deleteLink":"(hidden)","link":"https://files.example/a"}}"#,
            ),
            (
                r#"{"deletion":{"id":17,"urls":["https://files.example/d/fake"]},"model_name":"a"}"#,
                r#"{"deletion":{"id":"(hidden)","urls":["(hidden)"]},"model_name":"a"}"#,
            ),
            (
                r#"{"message":"It exists. Delete it at https:\/\/files.example\/delete\/fake first."}"#,
                "It exists. Delete it at (hidden) first.",
            ),
            (
                r#"Warning in line 7 {"url":"https:\/\/files.example\/Remove?key=fake"}"#,
                r#"Warning in line 7 {"url":"(hidden)"}"#,
            ),
            // Many of these links look like any other one.
            (
                r#"Warning in line 7 {"deleteLink":"https:\/\/files.example\/d\/fake"}"#,
                r#"Warning in line 7 {"deleteLink":"(hidden)"}"#,
            ),
            (
                r#"Warning in line 7 {"del_url":"https:\/\/files.example\/d\/fake"}"#,
                r#"Warning in line 7 {"del_url":"(hidden)"}"#,
            ),
            (
                r#"{"error":"{\"deleteLink\":\"https://files.example/d/fake\"}"}"#,
                r#"{"deleteLink":"(hidden)"}"#,
            ),
            (
                r#"{"message":"It exists. Delete it at https://files.example/d/fake first."}"#,
                "It exists. Delete it at (hidden) first.",
            ),
            (
                "It exists, see https://files.example/a. Remove it at https://files.example/d/fake.",
                "It exists, see (hidden) Remove it at (hidden)",
            ),
        ] {
            let told = told(&target, answer);

            assert!(told.ends_with(&format!(": HTTP 409: {details}")), "{told}");
            assert!(!told.contains("fake"), "{told}");
        }

        // Any other link can help.
        assert!(told(&target, "Ask at https://files.example/help").contains("https://"));
    }
}
