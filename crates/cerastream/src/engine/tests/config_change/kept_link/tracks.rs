use super::*;
use std::process::Command;

fn strict(cmd: &mut Command) -> Vec<u8> {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn starts(bytes: &[u8], pid: u16) -> Vec<usize> {
    bytes
        .as_chunks::<188>()
        .0
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            p[1] & 64 != 0 && p[3] & 16 != 0 && u16::from_be_bytes([p[1] & 31, p[2]]) == pid
        })
        .map(|(i, _)| i * 188)
        .collect()
}

// Decode H.264 and AAC in a single demux. Check the last access unit too,
// regardless of whether another start follows it. Never synthesize EOS bytes.
pub(super) fn tracks(bytes: &[u8]) -> Vec<usize> {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(bytes).unwrap();
    let options = [
        "-v",
        "warning",
        "-threads",
        "2",
        "-err_detect",
        "explode",
        "-f",
        "mpegts",
    ];
    let entries =
        "stream=codec_name,sample_rate:frame=media_type,pts,pkt_pos,key_frame,channels,nb_samples";
    let data = strict(
        Command::new("ffprobe")
            .args(options)
            .args([
                "-show_frames",
                "-show_streams",
                "-show_entries",
                entries,
                "-of",
                "json",
            ])
            .arg(file.path()),
    );
    let info: serde_json::Value = serde_json::from_slice(&data).unwrap();
    let streams = info["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 2);
    assert!(streams.iter().any(|s| s["codec_name"] == "h264"));
    assert!(streams
        .iter()
        .any(|s| s["codec_name"] == "aac" && s["sample_rate"] == "48000"));
    let times = timeline::times(bytes);
    let pictures = starts(bytes, 65);
    let sounds = starts(bytes, 66);
    for (kind, pos, pts) in [
        ("video", &pictures, &times.video),
        ("audio", &sounds, &times.audio),
    ] {
        let rows = info["frames"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["media_type"] == kind);
        let mut n = 0;
        for row in rows {
            assert_eq!(row["pkt_pos"], pos[n].to_string(), "{kind} {n}");
            assert_eq!(row["pts"], pts[n], "{kind} {n}");
            if kind == "audio" {
                assert_eq!(row["channels"], 2);
                assert_eq!(row["nb_samples"], 1024);
            } else if n == 0 {
                assert_eq!(row["key_frame"], 1);
            }
            n += 1;
        }
        assert_eq!(n, pts.len(), "{kind} missing decoded tail");
        assert_eq!(n, pos.len());
    }
    let pcm = strict(
        Command::new("ffmpeg")
            .args(["-nostdin", "-xerror", "-copyts"])
            .args(options)
            .arg("-i")
            .arg(file.path())
            .args([
                "-map",
                "0:a:0",
                "-c:a",
                "pcm_s16le",
                "-f",
                "s16le",
                "pipe:1",
            ]),
    );
    assert_eq!(pcm.len(), sounds.len() * 4096);
    // 750 Hz at 48 kHz: 16 cycles per AAC block. Check both channels
    // away from encoder priming at each graph opening.
    for channel in [0, 2] {
        let mut tone = Vec::new();
        for block in pcm.as_chunks::<4096>().0 {
            let sample =
                |i: usize| i16::from_le_bytes([block[i * 4 + channel], block[i * 4 + channel + 1]]);
            let crossings = (1..1024)
                .filter(|&i| sample(i - 1) <= 0 && sample(i) > 0)
                .count();
            tone.push((15..=17).contains(&crossings) && (0..1024).any(|i| sample(i) > 5000));
        }
        assert!(
            tone.len() >= 8 && tone.windows(8).all(|w| w.contains(&true)),
            "missing 750 Hz tone"
        );
    }
    pictures
}
