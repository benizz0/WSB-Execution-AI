//! Transport tests on local files (host only). They exercise the code paths
//! used in the sandbox (including FILE_FLAG_NO_BUFFERING reads) but cannot
//! reproduce the mapped-folder caching behaviour: see docs/benchmark.md.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use wsb_core::protocol::{Frame, FrameReader, MessageType, ReadError, write_frame};
use wsb_core::transport::*;

fn tmpdir(name: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "transport-{name}-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

const FAST: PollConfig = PollConfig {
    min: Duration::from_millis(1),
    max: Duration::from_millis(5),
};

fn pair(
    name: &str,
    format: Format,
    cap: u64,
    unbuffered: bool,
) -> (FileWriter, FileReader, PathBuf) {
    let p = tmpdir(name).join("stream.bin");
    let id = create_transport_file(&p, format, cap).unwrap();
    let w = FileWriter::open(&p, format, cap, false, false, Some(id)).unwrap();
    let r = FileReader::open(&p, format, FAST, cap, unbuffered, Some(id)).unwrap();
    (w, r, p)
}

fn all_formats() -> [(Format, bool); 3] {
    [
        (Format::Log, true),
        (Format::Log, false),
        (Format::Append, false),
    ]
}

#[test]
fn binary_round_trip_all_formats() {
    for (i, (fmt, unbuf)) in all_formats().into_iter().enumerate() {
        let (mut w, mut r, _) = pair(&format!("bin{i}"), fmt, 1 << 20, unbuf);
        let data: Vec<u8> = (0..100_000u32).map(|x| (x * 7 % 256) as u8).collect();
        w.write_all(&data).unwrap();
        let mut got = vec![0u8; data.len()];
        r.read_exact(
            &mut got,
            Some(Instant::now() + Duration::from_secs(5)),
            None,
        )
        .unwrap();
        assert_eq!(got, data, "{fmt:?} unbuffered={unbuf}");
    }
}

#[test]
fn partial_reads_and_writes() {
    for (i, (fmt, unbuf)) in all_formats().into_iter().enumerate() {
        let (mut w, mut r, _) = pair(&format!("partial{i}"), fmt, 1 << 20, unbuf);
        w.write_all(b"hello").unwrap();
        let mut b = [0u8; 3];
        assert_eq!(r.try_read(&mut b).unwrap(), 3);
        assert_eq!(&b, b"hel");
        let mut b = [0u8; 10];
        assert_eq!(r.try_read(&mut b).unwrap(), 2);
        assert_eq!(&b[..2], b"lo");
        assert_eq!(r.try_read(&mut b).unwrap(), 0, "end of data is not EOF");
        w.write_all(b"world").unwrap();
        assert_eq!(r.try_read(&mut b).unwrap(), 5);
    }
}

#[test]
fn read_timeout_and_cancel() {
    let (_w, mut r, _) = pair("timeout", Format::Log, 1 << 16, true);
    let t = Instant::now();
    let e = r.read(&mut [0u8; 4], Some(t + Duration::from_millis(150)), None);
    assert!(matches!(e, Err(TransportError::TimedOut)));
    assert!(t.elapsed() >= Duration::from_millis(150));
    assert!(t.elapsed() < Duration::from_secs(2));

    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    let h = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        c.store(true, Ordering::SeqCst);
    });
    let t = Instant::now();
    let e = r.read(&mut [0u8; 4], None, Some(&cancel));
    assert!(matches!(e, Err(TransportError::Cancelled)));
    assert!(t.elapsed() < Duration::from_secs(2));
    h.join().unwrap();
}

#[test]
fn concurrent_writer_and_reader() {
    for (i, (fmt, unbuf)) in all_formats().into_iter().enumerate() {
        let (mut w, mut r, _) = pair(&format!("conc{i}"), fmt, 8 << 20, unbuf);
        let writer = std::thread::spawn(move || {
            for n in 0..2000u32 {
                let chunk = vec![(n % 251) as u8; (n % 97 + 1) as usize];
                w.write_all(&chunk).unwrap();
            }
        });
        let mut expected = Vec::new();
        for n in 0..2000u32 {
            expected.extend(std::iter::repeat_n((n % 251) as u8, (n % 97 + 1) as usize));
        }
        let mut got = vec![0u8; expected.len()];
        r.read_exact(
            &mut got,
            Some(Instant::now() + Duration::from_secs(30)),
            None,
        )
        .unwrap();
        writer.join().unwrap();
        assert_eq!(got, expected, "{fmt:?}");
    }
}

#[test]
fn shared_log_writers_append_after_each_other() {
    // Two writers on the same log file (as two host CLI processes would do,
    // serialized by host.lock) must not overwrite each other.
    let p = tmpdir("shared").join("stream.bin");
    let id = create_transport_file(&p, Format::Log, 1 << 16).unwrap();
    let mut a = FileWriter::open(&p, Format::Log, 1 << 16, false, true, Some(id)).unwrap();
    let mut b = FileWriter::open(&p, Format::Log, 1 << 16, false, true, Some(id)).unwrap();
    a.write_all(b"AAA").unwrap();
    b.write_all(b"BBB").unwrap();
    a.write_all(b"CCC").unwrap();
    let mut r = FileReader::open(&p, Format::Log, FAST, 1 << 16, true, Some(id)).unwrap();
    let mut got = [0u8; 9];
    r.read_exact(
        &mut got,
        Some(Instant::now() + Duration::from_secs(2)),
        None,
    )
    .unwrap();
    assert_eq!(&got, b"AAABBBCCC");
}

#[test]
fn size_limit_is_enforced() {
    for (i, (fmt, unbuf)) in all_formats().into_iter().enumerate() {
        let (mut w, mut r, _) = pair(&format!("limit{i}"), fmt, 1000, unbuf);
        w.write_all(&[1u8; 600]).unwrap();
        assert!(matches!(
            w.write_all(&[1u8; 600]),
            Err(TransportError::LimitReached { .. })
        ));
        w.write_all(&[2u8; 400]).unwrap();
        let mut got = vec![0u8; 1000];
        r.read_exact(
            &mut got,
            Some(Instant::now() + Duration::from_secs(2)),
            None,
        )
        .unwrap();
        assert!(matches!(
            r.read(&mut [0u8; 1], None, None),
            Err(TransportError::LimitReached { .. })
        ));
    }
}

#[test]
fn reader_never_reads_beyond_limit_of_append_file() {
    // A misbehaving peer writes far beyond the agreed limit.
    let p = tmpdir("overflow").join("stream.bin");
    std::fs::write(&p, vec![7u8; 5000]).unwrap();
    let mut r = FileReader::open(&p, Format::Append, FAST, 1000, false, None).unwrap();
    let mut buf = vec![0u8; 4096];
    let mut total = 0;
    loop {
        match r.try_read(&mut buf) {
            Ok(n) => total += n,
            Err(TransportError::LimitReached { .. }) => break,
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!(total, 1000);
}

#[test]
fn deletion_is_detected_as_disconnection() {
    let (w, mut r, p) = pair("delete", Format::Append, 1 << 16, false);
    drop(w);
    std::fs::remove_file(&p).unwrap();
    let e = r.read(
        &mut [0u8; 1],
        Some(Instant::now() + Duration::from_secs(5)),
        None,
    );
    assert!(matches!(e, Err(TransportError::Disconnected(_))), "{e:?}");
}

#[test]
fn replacement_is_detected() {
    let (w, r, p) = pair("replace", Format::Append, 1 << 16, false);
    let id = r.identity();
    drop((w, r));
    std::fs::remove_file(&p).unwrap();
    std::fs::write(&p, b"evil").unwrap();
    assert!(matches!(
        FileReader::open(&p, Format::Append, FAST, 1 << 16, false, Some(id)),
        Err(TransportError::Disconnected(_))
    ));
}

#[test]
fn corrupt_log_header_is_rejected() {
    let p = tmpdir("corrupt").join("stream.bin");
    std::fs::write(&p, [0u8; 64]).unwrap();
    assert!(FileReader::open(&p, Format::Log, FAST, 32, true, None).is_err());

    // Valid magic but committed length beyond capacity (hostile peer).
    let p = tmpdir("corrupt2").join("s.bin");
    create_transport_file(&p, Format::Log, 64).unwrap();
    let mut h = std::fs::read(&p).unwrap();
    let committed: u64 = 1 << 40;
    h[8..16].copy_from_slice(&committed.to_le_bytes());
    h[16..24].copy_from_slice(&(!committed).to_le_bytes());
    std::fs::write(&p, &h).unwrap();
    let r = FileReader::open(&p, Format::Log, FAST, 64, true, None)
        .and_then(|mut r| r.try_read(&mut [0u8; 16]));
    assert!(matches!(r, Err(TransportError::Disconnected(_))), "{r:?}");
}

#[test]
fn frames_over_transport_and_invalid_stream_stops() {
    let (mut w, r, _) = pair("frames", Format::Log, 1 << 20, true);
    let mut fr = FrameReader::new(r, 1 << 20);
    for i in 0..100u32 {
        write_frame(
            &mut w,
            &Frame::new(MessageType::Stdout, i, vec![i as u8; i as usize]),
            1 << 20,
        )
        .unwrap();
    }
    for i in 0..100u32 {
        let f = fr
            .read_frame(Some(Instant::now() + Duration::from_secs(2)), None)
            .unwrap();
        assert_eq!(f.stream_id, i);
        assert_eq!(f.payload.len(), i as usize);
    }
    // Garbage: the reader must report an invalid frame, not resynchronize.
    w.write_all(b"GARBAGE-GARBAGE-GARBAGE").unwrap();
    let e = fr.read_frame(Some(Instant::now() + Duration::from_secs(2)), None);
    assert!(matches!(e, Err(ReadError::Frame(_))));
}

#[test]
fn oversized_frame_rejected_without_waiting_for_payload() {
    let (mut w, r, _) = pair("oversize", Format::Log, 1 << 20, true);
    let mut fr = FrameReader::new(r, 1024);
    let f = Frame::new(MessageType::Stdout, 1, vec![0; 4096]);
    // Write only the header (claims 4096 > 1024).
    w.write_all(&f.encode(1 << 20).unwrap()[..16]).unwrap();
    let e = fr.read_frame(Some(Instant::now() + Duration::from_secs(2)), None);
    assert!(matches!(e, Err(ReadError::Frame(_))));
}

#[test]
fn segment_paths_are_derived_from_the_first_file() {
    use wsb_core::transport::file_stream::segment_path;
    let base = PathBuf::from(r"C:\bridge\tx\stream.bin");
    assert_eq!(segment_path(&base, 0), base);
    assert_eq!(
        segment_path(&base, 1),
        PathBuf::from(r"C:\bridge\tx\stream.1.bin")
    );
    assert_eq!(
        segment_path(&PathBuf::from(r"C:\b\desktop.bin"), 42),
        PathBuf::from(r"C:\b\desktop.42.bin")
    );
}

#[test]
fn log_header_records_the_segment_number() {
    use wsb_core::transport::file_stream::create_segment_file;
    let d = tmpdir("segment");
    let first = d.join("stream.bin");
    let id0 = create_transport_file(&first, Format::Log, 4096).unwrap();
    let mut r0 = FileReader::open(&first, Format::Log, FAST, 4096, true, Some(id0)).unwrap();
    assert_eq!(r0.segment().unwrap(), 0);
    let next = d.join("stream.5.bin");
    let id5 = create_segment_file(&next, Format::Log, 4096, 5).unwrap();
    let mut w = FileWriter::open(&next, Format::Log, 4096, false, true, Some(id5)).unwrap();
    w.write_all(b"data").unwrap();
    assert_eq!(w.refresh().unwrap(), 4);
    let mut r5 = FileReader::open(&next, Format::Log, FAST, 4096, true, Some(id5)).unwrap();
    // Writes publish the committed length only: the number stays.
    assert_eq!(r5.segment().unwrap(), 5);
    let mut buf = [0u8; 8];
    assert_eq!(r5.try_read(&mut buf).unwrap(), 4);
    assert_eq!(&buf[..4], b"data");
    // An append file has no header, hence no number.
    let rx = d.join("rx.bin");
    let idr = create_segment_file(&rx, Format::Append, 4096, 5).unwrap();
    let mut ra = FileReader::open(&rx, Format::Append, FAST, 4096, false, Some(idr)).unwrap();
    assert!(ra.segment().is_err());
    assert_eq!(ra.file_len().unwrap(), 0);
}

#[test]
fn shared_writer_refresh_sees_other_writers() {
    let (mut a, _r, p) = pair("refresh", Format::Log, 4096, false);
    let mut b = FileWriter::open(&p, Format::Log, 4096, false, true, None).unwrap();
    a.write_all(b"12345").unwrap();
    assert_eq!(b.len(), 0);
    assert_eq!(b.refresh().unwrap(), 5);
    assert_eq!(b.capacity(), 4096);
}
