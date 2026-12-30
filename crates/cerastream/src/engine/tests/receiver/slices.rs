pub(super) fn timestamp(p: &[u8], random: bool) -> u64 {
    assert!(p.len() >= 26 && p[..4] == [0, 0, 1, 0xe0]);
    assert_eq!(&p[6..9], &[0x81, 0x80, 5]);
    assert_eq!((p[9] & 0xf1, p[11] & 1, p[13] & 1), (0x21, 1, 1));
    assert_eq!(&p[14..19], &[0, 0, 0, 1, 9]);
    assert_eq!(p[19], if random { 0x10 } else { 0x30 });
    assert_eq!(&p[20..24], &[0, 0, 0, 1]);
    assert_eq!(p[24], if random { 0x67 } else { 0x41 });
    if !random {
        assert_ne!(p[25] & 0x80, 0, "first slice must start at zero");
    }
    (u64::from(p[9] & 14) << 29)
        | (u64::from(p[10]) << 22)
        | (u64::from(p[11] & 254) << 14)
        | (u64::from(p[12]) << 7)
        | u64::from(p[13] >> 1)
}

// This progressive fixture uses PPS 0 and a four-bit frame number. Read just
// first_mb_in_slice, slice class, PPS and frame number. At most 37 bits, no
// escape in this bounded prefix; never infer a slice count from thread count.
fn slice_start(body: &[u8], random: bool) -> (u64, u64) {
    assert!(body.len() >= 6, "short slice");
    let mut prefix = [0; 8];
    prefix[..5].copy_from_slice(&body[..5]);
    assert!(!body[..5].windows(3).any(|s| s == [0, 0, 3]));
    let word = u64::from_be_bytes(prefix);
    let zeros = word.leading_zeros();
    assert!(zeros <= 12, "invalid slice start");
    let width = 2 * zeros + 1;
    let mb = (word >> (64 - width)) - 1;
    // ue(7) or ue(5), then ue(0).
    let (bits, class_pps) = if random { (8, 0x11) } else { (6, 0x0d) };
    let rest = word << width;
    assert_eq!(
        rest >> (64 - bits),
        class_pps,
        "unexpected slice class or PPS"
    );
    let frame = (rest << bits) >> 60;
    assert!(!random || frame == 0);
    (mb, frame)
}

pub(super) fn check_picture(data: &[u8], random: bool, size: &str) -> Vec<u64> {
    let limit = match size {
        "1280x720" => 80 * 45,
        "1920x1080" => 120 * 68,
        _ => panic!("unexpected fixture size"),
    };
    let mut nals = data[14..]
        .windows(3)
        .enumerate()
        .filter(|(_, n)| *n == [0, 0, 1])
        .map(|(i, _)| &data[17 + i..])
        .peekable();
    assert_eq!(nals.next().unwrap()[0], 9);
    if random {
        assert_eq!(nals.next().unwrap()[0], 0x67);
        assert_eq!(nals.next().unwrap()[0], 0x68);
        if nals.peek().is_some_and(|n| n[0] == 6) {
            let _ = nals.next();
        }
    }
    let mut starts = Vec::new();
    let mut frame = None;
    while let Some(slice) = nals.next() {
        let following = nals.peek().map_or(0, |next| next.len() + 4);
        assert_eq!(slice[0], if random { 0x65 } else { 0x41 });
        let end = slice.len().checked_sub(following).unwrap();
        let (mb, number) = slice_start(&slice[1..end], random);
        assert_eq!(*frame.get_or_insert(number), number, "mixed picture");
        assert!(mb < limit && starts.last().map_or(mb == 0, |prev| *prev < mb));
        starts.push(mb);
    }
    assert!(!starts.is_empty());
    starts
}
