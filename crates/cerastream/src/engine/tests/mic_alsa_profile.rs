use super::*;
use std::process::Command;

const CASE: &str =
    "engine::mic_routes::alsa::tests::stock_alsasrc_does_not_fall_through_private_pcm";
const MANAGER_ENV: &str = "CERASTREAM_SYNTHETIC_ALSA_PCM_CHILD";
const AMBIENT: &str = "\
pcm.hw {
    @args [ CARD DEV SUBDEV ]
    @args { CARD.type integer DEV.type integer SUBDEV.type integer }
    type null
}
pcm.cerastream_verified {
    @args [ CARD DEV SUBDEV ]
    @args { CARD.type integer DEV.type integer SUBDEV.type integer }
    type null
}
";

#[test]
fn stock_alsasrc_does_not_fall_through_private_pcm() {
    // Synthetic PCM only: the ambient names resolve to ALSA null, while the
    // qualified profile points at a verified nonexistent card. Do not PLAY.
    if std::env::var_os(MANAGER_ENV).is_some() {
        test_private_pcm_open();
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let ambient = temp.path().join("asound.conf");
    fs::write(&ambient, AMBIENT).unwrap();
    fs::write(temp.path().join("ucm.conf"), TOP).unwrap();
    fs::write(temp.path().join("capture.conf"), CAPTURE).unwrap();
    assert!(profile_files(temp.path()));
    let output = Command::new("/usr/bin/timeout")
        .args(["-s", "KILL", "10s"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", CASE, "--nocapture"])
        .env(MANAGER_ENV, "1")
        .env("ALSA_CONFIG_PATH", &ambient)
        .env("ALSA_CONFIG_UCM2", temp.path())
        .output()
        .unwrap();
    assert!(
        output.status.success()
            && String::from_utf8_lossy(&output.stdout).contains("private-route-witness"),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn test_private_pcm_open() {
    assert!(!Path::new("/dev/snd/controlC4242").exists());
    assert!(!Path::new("/dev/snd/pcmC4242D0c").exists());
    gst::init().unwrap();
    let source = gst::ElementFactory::make("alsasrc").build().unwrap();
    let opens = |name: &str| {
        source.set_property("device", name);
        let result = source.set_state(gst::State::Ready).is_ok();
        source.set_state(gst::State::Null).unwrap();
        result
    };
    let manager = Manager::open().expect("package-owned virtual UCM");
    let private = manager.device(4242, 0).expect("exact type-hw profile");
    assert!(set_alsa_device(&source, AlsaDevice::Selection(&private)).is_err());
    set_alsa_device(&source, AlsaDevice::PrivateUcm(&private)).unwrap();
    assert_eq!(source.property::<String>("device"), private);
    let unprefixed = private.split_once('.').unwrap().1;
    assert!(opens("hw:CARD=4242,DEV=0,SUBDEV=0"));
    assert!(opens(unprefixed), "the competing site alias must open");
    assert!(!opens(&private), "private open must not use the site alias");
    drop(manager);
    assert!(
        !opens(&private),
        "an expired private prefix must not fall through"
    );
    println!("private-route-witness");
}
