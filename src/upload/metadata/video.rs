//! Videos that hold nothing about whoever made them, as the recordings of `ShareR`.

use std::io::SeekFrom;

use anyhow::Result;

use super::{BufferedImage, ReadSeek, read_exact};

/// Tells the box with the picture of a recording from the boxes of other programs.
pub const RECORDING_COVER_ID: [u8; 16] = [
    0x6b, 0x1e, 0x0d, 0x92, 0x4f, 0x3a, 0x4c, 0x57, 0x9d, 0x28, 0xe1, 0x70, 0x5a, 0xb3, 0xc6, 0x14,
];

type Kind = [u8; 4];

/// Stands for the file itself, in which the outermost boxes are.
const FILE: Kind = [0; 4];
/// What `FFmpeg` writes about the only track of a recording. Phones and cameras name theirs.
const PICTURES: &[u8; 37] = b"\0\0\0\0\0\0\0\0vide\0\0\0\0\0\0\0\0\0\0\0\0VideoHandler\0";

/// What a box means for the question whether a file tells anything.
enum Content {
    /// Other boxes, after this many bytes.
    Boxes(u64),
    /// Pictures, or how they are stored.
    Pictures,
    /// Numbers that begin with when the file was made and changed.
    Times,
    /// What the track is, and a name for it.
    Track,
    /// The program that wrote the file.
    Encoder,
    /// The first picture once more, or something of another program.
    Extension,
}

/// The content of a box that `FFmpeg` writes into a recording. Nothing for all others.
///
/// The boxes that only describe the pictures stay closed, because no metadata belongs there.
/// Another version of `FFmpeg` may write other numbers into them.
fn content(parent: Kind, kind: Kind) -> Option<Content> {
    Some(match (&parent, &kind) {
        (&FILE, b"moov")
        | (b"moov", b"trak" | b"udta")
        | (b"trak", b"mdia")
        | (b"meta", b"ilst") => Content::Boxes(0),
        // A version and flags come first.
        (b"udta", b"meta") => Content::Boxes(4),
        (&FILE, b"ftyp" | b"moof" | b"mdat")
        | (b"moov", b"mvex")
        | (b"trak", b"edts")
        | (b"mdia", b"minf")
        | (b"meta", b"hdlr") => Content::Pictures,
        (b"moov", b"mvhd") | (b"trak", b"tkhd") | (b"mdia", b"mdhd") => Content::Times,
        (b"mdia", b"hdlr") => Content::Track,
        (b"ilst", b"\xa9too") => Content::Encoder,
        (&FILE, b"uuid") => Content::Extension,
        _ => return None,
    })
}

/// Whether an MP4 file consists only of what a recording of `ShareR` consists of.
///
/// Such a file tells no place, no time, and no device, whoever made it.
/// Everything that is not known here can tell something.
pub(in crate::upload) fn tells_nothing(reader: &mut dyn ReadSeek, length: u64) -> Result<bool> {
    let result = is_plain(&mut BufferedImage::new(reader)?, length);

    reader.seek(SeekFrom::Start(0))?;
    result
}

fn is_plain(reader: &mut dyn ReadSeek, length: u64) -> Result<bool> {
    // The boxes that are being read, and where they end. The table allows only a few levels.
    let mut open = vec![(FILE, length)];
    let mut position = 0;

    while let Some(&(parent, end)) = open.last() {
        if position == end {
            open.pop();
            continue;
        }

        reader.seek(SeekFrom::Start(position))?;
        let Some((kind, start, next)) = read_box(reader, position, end)? else {
            return Ok(false);
        };
        let size = next - start;
        let is_plain = match content(parent, kind) {
            Some(Content::Boxes(skipped)) if skipped <= size => {
                open.push((kind, next));
                position = start + skipped;
                continue;
            }

            Some(Content::Pictures) => true,

            Some(Content::Times) if size >= 20 => has_no_times(&read_exact(reader)?),

            Some(Content::Track) if size == 37 => &read_exact::<37>(reader)? == PICTURES,

            Some(Content::Encoder) if size >= 20 => read_exact::<20>(reader)?.ends_with(b"Lavf"),

            Some(Content::Extension) if size >= 16 => {
                read_exact::<16>(reader)? == RECORDING_COVER_ID
            }

            _ => false,
        };

        if !is_plain {
            return Ok(false);
        }

        position = next;
    }

    Ok(true)
}

/// The kind of the box at `position`, where its content starts, and where it ends.
///
/// Returns nothing if there is no complete box before `end`.
fn read_box(
    reader: &mut dyn ReadSeek,
    position: u64,
    end: u64,
) -> Result<Option<(Kind, u64, u64)>> {
    if end - position < 8 {
        return Ok(None);
    }

    let mut start = position + 8;
    let mut size = u64::from(u32::from_be_bytes(read_exact(reader)?));
    let kind = read_exact(reader)?;

    if size == 1 && end - start >= 8 {
        start += 8;
        size = u64::from_be_bytes(read_exact(reader)?);
    }

    Ok(position
        .checked_add(size)
        .filter(|next| (start..=end).contains(next))
        .map(|next| (kind, start, next)))
}

/// Whether the times at the beginning of a box say nothing. They are longer in version 1.
fn has_no_times(beginning: &[u8; 20]) -> bool {
    let times = if beginning[0] == 0 { 4..12 } else { 4..20 };

    beginning[times].iter().all(|byte| *byte == 0)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    /// One box with its length in front.
    fn boxed(kind: Kind, content: &[u8]) -> Vec<u8> {
        let size = u32::try_from(content.len() + 8).unwrap();

        [size.to_be_bytes().as_slice(), &kind, content].concat()
    }

    /// What differs between a recording of `ShareR` and the film of a phone.
    struct Film {
        /// When it was made.
        time: u32,
        track: &'static [u8],
        /// The boxes in `udta`, where phones write down the place.
        about: Vec<u8>,
        /// Whatever comes after the pictures.
        end: Vec<u8>,
    }

    impl Film {
        fn recording() -> Self {
            let encoder = boxed(*b"data", b"\0\0\0\x01\0\0\0\0Lavf61.1.100");
            let list = boxed(*b"ilst", &boxed(*b"\xa9too", &encoder));
            let kind = boxed(*b"hdlr", b"\0\0\0\0\0\0\0\0mdirappl\0\0\0\0\0\0\0\0\0");

            Self {
                time: 0,
                track: PICTURES,
                about: boxed(*b"meta", &[[0; 4].as_slice(), &kind, &list].concat()),
                end: boxed(*b"uuid", &[&RECORDING_COVER_ID[..], b"a picture"].concat()),
            }
        }

        fn bytes(&self) -> Vec<u8> {
            let times = [&[0; 8][..], &self.time.to_be_bytes(), &[0; 16]].concat();
            let media = [
                boxed(*b"mdhd", &times),
                boxed(*b"hdlr", self.track),
                boxed(*b"minf", &boxed(*b"stbl", &boxed(*b"stsd", b"H.264"))),
            ];
            let track = [boxed(*b"tkhd", &times), boxed(*b"mdia", &media.concat())];
            let index = [
                boxed(*b"mvhd", &times),
                boxed(*b"trak", &track.concat()),
                boxed(*b"udta", &self.about),
            ];
            let fragment = boxed(*b"traf", &boxed(*b"trun", &[0; 28]));

            [
                boxed(*b"ftyp", b"iso5\0\0\x02\0iso5iso6mp41"),
                boxed(*b"moov", &index.concat()),
                boxed(*b"moof", &fragment),
                boxed(*b"mdat", b"pictures"),
                // The same with a long length, which large files need.
                b"\0\0\0\x01mdat\0\0\0\0\0\0\0\x18pictures".to_vec(),
                self.end.clone(),
            ]
            .concat()
        }
    }

    fn tells_nothing(bytes: &[u8]) -> bool {
        let mut file = Cursor::new(bytes);
        let answer = super::tells_nothing(&mut file, u64::try_from(bytes.len()).unwrap()).unwrap();

        assert_eq!(file.position(), 0, "it is sent from here");
        answer
    }

    #[test]
    fn a_recording_tells_nothing_with_and_without_its_cover() {
        let mut recording = Film::recording();

        assert!(tells_nothing(&recording.bytes()));
        recording.end.clear();
        assert!(tells_nothing(&recording.bytes()));
    }

    #[test]
    fn a_place_a_time_or_a_device_makes_a_difference() {
        let place = boxed(*b"\xa9xyz", b"\0\x12\x15\xc7+48.1371+011.5754/");

        for film in [
            Film {
                time: 3_900_000_000,
                ..Film::recording()
            },
            Film {
                track: b"\0\0\0\0\0\0\0\0vide\0\0\0\0\0\0\0\0\0\0\0\0Phone Camera\0",
                ..Film::recording()
            },
            Film {
                track: b"\0\0\0\0\0\0\0\0soun\0\0\0\0\0\0\0\0\0\0\0\0SoundHandler\0",
                ..Film::recording()
            },
            Film {
                about: place.clone(),
                ..Film::recording()
            },
            Film {
                about: [Film::recording().about, place.clone()].concat(),
                ..Film::recording()
            },
            Film {
                about: boxed(*b"meta", &[0; 2]),
                ..Film::recording()
            },
            Film {
                end: boxed(*b"uuid", b"XMP of a program, or anything else"),
                ..Film::recording()
            },
            Film {
                end: boxed(*b"udta", &place),
                ..Film::recording()
            },
            Film {
                end: boxed(*b"free", &place),
                ..Film::recording()
            },
        ] {
            let bytes = film.bytes();

            assert!(!tells_nothing(&bytes), "{}", bytes.escape_ascii());
        }
    }

    #[test]
    fn what_is_not_built_of_whole_boxes_can_tell_anything() {
        let recording = Film {
            end: Vec::new(),
            ..Film::recording()
        }
        .bytes();
        let cut = &recording[..recording.len() - 1];
        // The rest of the file belongs to such a box, whatever it is.
        let endless = b"\0\0\0\0mdat and the rest".as_slice();

        assert!(!tells_nothing(cut));

        for end in [
            endless,
            b"home",
            b"taken at home",
            b"\0\0\0\x01mdat",
            b"\0\0\0\x01mdat\xff\xff\xff\xff\xff\xff\xff\xff",
            b"\0\0\0\x01mdat\0\0\0\0\0\0\0\x0f",
        ] {
            assert!(
                !tells_nothing(&[&recording, end].concat()),
                "{}",
                end.escape_ascii()
            );
        }
    }
}
