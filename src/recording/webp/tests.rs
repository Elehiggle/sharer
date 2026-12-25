use std::io::Cursor;

use webp_animation::{Decoder, Frame};

use super::{Added, Area, Ending, FrameWriter as _, WebpWriter, encoder::encode};

const SIZE: (u32, u32) = (320, 200);
const MANY: u64 = 256 * 1024 * 1024;

type Writer = WebpWriter<Cursor<Vec<u8>>>;

fn writer(max_bytes: u64) -> Writer {
    WebpWriter::new(Cursor::new(Vec::new()), SIZE, max_bytes).unwrap()
}

/// Stripes of text-like detail on white, with a dark square whose corner is at `left`.
fn frame(left: u32) -> Vec<u8> {
    (0..SIZE.1)
        .flat_map(|y| (0..SIZE.0).map(move |x| (x, y)))
        .flat_map(|(x, y)| {
            let is_square = (left..left + 40).contains(&x) && (80..120).contains(&y);
            let is_text = y < 40 && (x / 3 + y / 5).is_multiple_of(2);
            let shade = if is_square {
                20
            } else if is_text {
                90
            } else {
                255
            };

            [shade, shade, shade, 255]
        })
        .collect()
}

fn finish(writer: Writer, timestamp: i32) -> (Vec<u8>, Ending) {
    let finished = writer.finish(timestamp).unwrap();
    let bytes = finished.output.into_inner();

    assert_eq!(u64::try_from(bytes.len()).unwrap(), finished.length);

    (bytes, finished.ending)
}

fn decode(bytes: &[u8]) -> Vec<Frame> {
    let decoder = Decoder::new(bytes).unwrap();

    assert_eq!(decoder.dimensions(), SIZE);
    decoder.into_iter().collect()
}

/// The sizes of the frames in the file, one `ANMF` chunk after the other.
fn areas(bytes: &[u8]) -> Vec<(u32, u32)> {
    let number = |at: usize, length: usize| {
        bytes[at..at + length]
            .iter()
            .rev()
            .fold(0, |number, byte| number << 8 | u32::from(*byte))
    };
    let mut position = 44;
    let mut areas = Vec::new();

    while position < bytes.len() {
        assert_eq!(&bytes[position..position + 4], b"ANMF");
        areas.push((number(position + 14, 3) + 1, number(position + 17, 3) + 1));
        position += 8 + usize::try_from(number(position + 4, 4)).unwrap();
    }

    areas
}

#[test]
fn a_screen_that_stays_the_same_is_one_frame() {
    let mut writer = writer(MANY);

    for timestamp in [0, 33, 66, 100] {
        let again = (timestamp != 66).then(|| frame(10));

        assert_eq!(writer.add_rgba(again, timestamp).unwrap(), Added::Kept);
    }

    assert_eq!(writer.add_rgba(Some(frame(60)), 133).unwrap(), Added::Kept);
    let (bytes, ending) = finish(writer, 5_000);
    let frames = decode(&bytes);

    assert!(matches!(ending, Ending::Requested));
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].timestamp(), 133);
    assert_eq!(frames[1].timestamp(), 5_000);
}

#[test]
fn a_small_change_costs_a_small_frame() {
    let mut writer = writer(MANY);

    for (left, timestamp) in [(10, 0), (12, 33), (250, 66)] {
        writer.add_rgba(Some(frame(left)), timestamp).unwrap();
    }

    let (bytes, _) = finish(writer, 100);

    assert_eq!(areas(&bytes), [SIZE, (64, 64), (304, 64)]);
}

#[test]
fn what_has_moved_leaves_nothing_behind() {
    let mut moving = writer(MANY);
    let mut still = writer(MANY);

    // More frames than there are threads, so some of them wait for their turn.
    for step in 0..24_u32 {
        let timestamp = i32::try_from(step * 33).unwrap();

        moving
            .add_rgba(Some(frame(10 + step * 11)), timestamp)
            .unwrap();
    }

    still.add_rgba(Some(frame(10 + 23 * 11)), 0).unwrap();
    let (moving, _) = finish(moving, 2_000);
    let (still, _) = finish(still, 2_000);
    let (moving, still) = (decode(&moving), decode(&still));

    assert_eq!(moving.len(), 24);
    // How far the white is off where the square has been, up to the block next to it.
    let shadow = |frame: &Frame| {
        (56..144)
            .flat_map(|y| (0..240).map(move |x| (y * 320 + x) * 4))
            .flat_map(|pixel| &frame.data()[pixel..pixel + 3])
            .map(|shade| 255 - shade)
            .max()
            .unwrap()
    };
    let (moved, fresh) = (shadow(&moving[23]), shadow(&still[0]));

    assert!(
        moved <= fresh + 1,
        "a shadow of {moved} codes, and {fresh} in a complete frame"
    );

    // Every frame shows its own place of the square, so none was mixed up with another.
    for (step, frame) in moving.iter().enumerate() {
        let shade = |x: usize| frame.data()[(100 * 320 + x) * 4];
        let left = 10 + step * 11;

        assert!(shade(left + 4) < 40, "frame {step}");
        assert!(shade(left - 5) > 235, "frame {step}");
        assert!(shade(left + 45) > 235, "frame {step}");
    }
}

#[test]
fn a_full_file_ends_with_the_last_frame_that_fits() {
    let first = encode(&frame(10), 320, Area::whole(SIZE)).unwrap();
    // One complete frame, and a little room that is not enough for a second.
    let limit = u64::try_from(44 + 24 + first.len() - 12).unwrap() + 60;
    let mut writer = writer(limit);
    let mut last = Added::Kept;

    for step in 0..40_u32 {
        let timestamp = i32::try_from(step * 33).unwrap();

        last = writer
            .add_rgba(Some(frame(10 + step * 5)), timestamp)
            .unwrap();

        if last == Added::Full {
            break;
        }
    }

    assert_eq!(last, Added::Full);
    let (bytes, _) = finish(writer, 5_000);
    let frames = decode(&bytes);

    assert_eq!(frames.len(), 1);
    // It does not stay in place of those that are missing.
    assert_eq!(frames[0].timestamp(), 33);
}

#[test]
fn a_file_that_gets_full_at_the_end_says_so() {
    let first = encode(&frame(10), 320, Area::whole(SIZE)).unwrap();
    let mut writer = writer(u64::try_from(44 + 24 + first.len() - 12).unwrap());

    writer.threads = 4;
    writer.add_rgba(Some(frame(10)), 0).unwrap();
    writer.add_rgba(Some(frame(60)), 33).unwrap();
    let (bytes, ending) = finish(writer, 100);

    assert!(matches!(ending, Ending::FileLimit));
    assert_eq!(decode(&bytes).len(), 1);
}
