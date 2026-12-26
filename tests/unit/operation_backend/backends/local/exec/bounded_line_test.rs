use super::*;

fn reader(payload: &[u8]) -> tokio::io::BufReader<&[u8]> {
    tokio::io::BufReader::new(payload)
}

#[tokio::test]
async fn short_line_is_returned_unchanged() {
    let mut input = reader(b"hello\nworld\n");
    let mut buf = Vec::new();

    let first = read_bounded_line(&mut input, &mut buf, 16).await.unwrap();
    assert_eq!(first, LineRead::Line { truncated: false });
    assert_eq!(buf, b"hello");

    let second = read_bounded_line(&mut input, &mut buf, 16).await.unwrap();
    assert_eq!(second, LineRead::Line { truncated: false });
    assert_eq!(buf, b"world");

    assert_eq!(
        read_bounded_line(&mut input, &mut buf, 16).await.unwrap(),
        LineRead::Eof
    );
}

#[tokio::test]
async fn overlong_line_keeps_only_prefix_and_stays_aligned() {
    let mut payload = vec![b'x'; 200];
    payload.push(b'\n');
    payload.extend_from_slice(b"second\n");
    let mut input = reader(&payload);
    let mut buf = Vec::new();

    let first = read_bounded_line(&mut input, &mut buf, 64).await.unwrap();
    assert_eq!(first, LineRead::Line { truncated: true });
    assert_eq!(buf.len(), 64, "buffer must respect the byte cap");

    // The discarded tail of the first line must not shift the second line.
    let second = read_bounded_line(&mut input, &mut buf, 64).await.unwrap();
    assert_eq!(second, LineRead::Line { truncated: false });
    assert_eq!(buf, b"second");
}

#[tokio::test]
async fn line_exactly_at_cap_is_not_marked_truncated() {
    let mut payload = vec![b'y'; 32];
    payload.push(b'\n');
    let mut input = reader(&payload);
    let mut buf = Vec::new();

    let read = read_bounded_line(&mut input, &mut buf, 32).await.unwrap();
    assert_eq!(read, LineRead::Line { truncated: false });
    assert_eq!(buf.len(), 32);
}

#[tokio::test]
async fn empty_input_reports_eof() {
    let mut input = reader(b"");
    let mut buf = Vec::new();

    assert_eq!(
        read_bounded_line(&mut input, &mut buf, 8).await.unwrap(),
        LineRead::Eof
    );
    assert!(buf.is_empty());
}

#[test]
fn trim_incomplete_utf8_backs_off_to_char_boundary() {
    let mut bytes = "é".as_bytes().to_vec();
    bytes.pop();
    trim_incomplete_utf8(&mut bytes);
    assert!(
        bytes.is_empty(),
        "the incomplete multi-byte suffix must be dropped"
    );

    let mut bytes = "aé".as_bytes().to_vec();
    bytes.pop();
    trim_incomplete_utf8(&mut bytes);
    assert_eq!(bytes, b"a", "the valid ASCII prefix must be kept");

    let mut bytes = "ok".as_bytes().to_vec();
    trim_incomplete_utf8(&mut bytes);
    assert_eq!(bytes, b"ok", "valid UTF-8 must be untouched");
}
