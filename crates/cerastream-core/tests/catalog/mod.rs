use cerastream_core::graph::{GraphSpec, Overrides, SourceKind};

pub fn historic_devices(source: SourceKind, overrides: &mut Overrides) {
    let (video, audio) = match source {
        SourceKind::Hdmi => (Some("/dev/hdmirx"), Some("hw:CARD=rockchiphdmiin")),
        SourceKind::UsbMjpeg => (Some("/dev/usb_capture"), Some("hw:CARD=usbaudio")),
        SourceKind::LibuvcH264 | SourceKind::UvcH265 => (None, Some("hw:5")),
        _ => (None, None),
    };
    overrides.video_device = video.map(str::to_string);
    overrides.audio_device = audio.map(str::to_string);
}

pub fn launch_line(graph: &GraphSpec) -> String {
    let name = |index: usize| {
        graph.elements[index]
            .name
            .clone()
            .unwrap_or_else(|| format!("element{index}"))
    };
    let incoming = |index| graph.links.iter().filter(|link| link.to == index).count();
    let outgoing = |index| graph.links.iter().filter(|link| link.from == index).count();
    let element = |index: usize| {
        let spec = &graph.elements[index];
        if spec.factory == "capsfilter" && incoming(index) == 1 && outgoing(index) <= 1 {
            return spec
                .prop_value("caps")
                .expect("capsfilter caps")
                .to_string();
        }
        let mut result = spec.factory.clone();
        if spec.name.is_some() || incoming(index) > 1 || outgoing(index) > 1 {
            result.push_str(&format!(" name={}", name(index)));
        }
        for (key, value) in &spec.props {
            let value = if value.contains(char::is_whitespace) && !value.starts_with(['\'', '"']) {
                format!("\"{value}\"")
            } else {
                value.clone()
            };
            result.push_str(&format!(" {key}={value}"));
        }
        result
    };
    let mut starts = Vec::new();
    for index in 0..graph.elements.len() {
        if incoming(index) == 0 || incoming(index) > 1 {
            starts.push((None, index));
        }
    }
    for link in &graph.links {
        if outgoing(link.from) > 1 {
            starts.push((Some(link), link.to));
        }
    }
    let mut chains = Vec::new();
    for (branch, start) in starts {
        let mut chain = Vec::new();
        if let Some(link) = branch {
            chain.push(format!(
                "{}.{}",
                name(link.from),
                link.from_pad.as_deref().unwrap_or("")
            ));
        }
        let mut index = start;
        loop {
            chain.push(element(index));
            let mut links = graph.links.iter().filter(|link| link.from == index);
            let Some(link) = links.next() else { break };
            if links.next().is_some() {
                break;
            }
            if incoming(link.to) > 1 {
                chain.push(format!(
                    "{}.{}",
                    name(link.to),
                    link.to_pad.as_deref().unwrap_or("")
                ));
                break;
            }
            index = link.to;
        }
        chains.push(chain.join(" ! "));
    }
    chains.join("  ")
}
