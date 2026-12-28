"""Private, bounded GStreamer observations for the first-colour SRT case."""

import io
import os
import re
import select
import subprocess
import sys

DEBUG = "GST_ELEMENT_FACTORY:5,videodecoder:5,GST_CAPS:5,GST_EVENT:5"
LIMIT = 8 * 1024 * 1024
FIELDS = {
    "format": r"\(string\)(I420|NV12|YV12|I420_10LE|P010_10LE)",
    "width": r"\(int\)([1-9][0-9]{0,4})",
    "height": r"\(int\)([1-9][0-9]{0,4})",
    "framerate": r"\(fraction\)([0-9]{1,6}/[1-9][0-9]{0,5})",
    "pixel-aspect-ratio": r"\(fraction\)([0-9]{1,6}/[1-9][0-9]{0,5})",
    "interlace-mode": r"\(string\)(progressive|interleaved|mixed|alternate)",
    "colorimetry": r"\(string\)(bt601|bt709|bt2020|sRGB)",
    "chroma-site": r"\(string\)(jpeg|mpeg2|dv|cosited)",
    "multiview-mode": r"\(string\)(mono|left|right|side-by-side|top-bottom)",
    "multiview-flags": r"\(GstVideoMultiviewFlagsSet\)(0:ffffffff)(?::[/a-z-]+)?",
}


def format_caps(caps: str) -> str | None:
    # Never echo a structure, arbitrary field name, URI, or flag description.
    parts = caps.split(", ")
    if parts[0] != "video/x-raw":
        return None
    fields = {}
    for part in parts[1:]:
        key, _, value = part.partition("=")
        if key in FIELDS:
            if key in fields:
                return None
            match = re.fullmatch(FIELDS[key], value)
            fields[key] = match[1] if match else "unknown"
    if not all(fields.get(k, "unknown") != "unknown" for k in ("format", "width", "height")):
        return None
    return " ".join(f"{key}={fields.get(key, 'absent')}" for key in FIELDS)


def report(trace: bytes, pid: int) -> None:
    # The publisher and plugin scanner inherit stderr. Only the test process
    # builds the program switch. A factory candidate is not a decoder in use.
    prefix = re.compile(rf"^\d+:\d\d:\d\d\.\d+ +{pid} +(?:0x)?[0-9a-f]+ +DEBUG +")
    created = set()
    pending = {}
    seen = set()
    for raw in io.BytesIO(trace[:LIMIT]):
        if len(raw) > 4096 or not raw.endswith(b"\n"):
            continue
        line = raw[:-1].decode("ascii", errors="replace")
        header = prefix.match(line)
        if not header:
            continue
        body = line[header.end() :]
        factory = re.fullmatch(
            r"GST_ELEMENT_FACTORY +gstelementfactory\.c:\d+:gst_element_factory_create_with_properties: "
            r'created element "(avdec_h264|openh264dec)"',
            body,
        )
        if factory:
            created.add(factory[1])
            continue
        current = re.fullmatch(
            r"GST_CAPS +gstpad\.c:\d+:gst_pad_(?:get|has)_current_caps:"
            r"<(avdec_h264-\d{1,3}|openh264dec\d{1,3}|video_switch):(src|sink_\d{1,3})> "
            r"(?:get|check) current pad caps (.+)",
            body,
        )
        negotiation = re.fullmatch(
            r"videodecoder +gstvideodecoder\.c:\d+:gst_video_decoder_negotiate_(default|pool):"
            r"<(avdec_h264-\d{1,3}|openh264dec\d{1,3})> (.+)",
            body,
        )
        event = re.fullmatch(
            r"GST_EVENT +gstpad\.c:\d+:gst_pad_send_event_unchecked:<video_switch:(sink_\d{1,3})> "
            r'have event type caps event: .*?, GstEventCaps, caps=\(caps\)"([^"]+)";',
            body,
        )
        if event:
            point = f"video_switch:{event[1]} event"
            caps = event[2].replace("\\", "")
        elif current or negotiation:
            if current:
                instance, pad, caps = current.groups()
                point = f"{instance}:{pad} current"
            else:
                # GstVideoDecoder logs "setting caps" before calling set_caps.
                # Only a successful set (or unchanged caps) proceeds to allocation.
                phase, instance, message = negotiation.groups()
                if phase == "default" and message.startswith("setting caps "):
                    pending[instance] = message.removeprefix("setting caps ")
                if phase != "pool" or message != "do query ALLOCATION" or instance not in pending:
                    continue
                caps = pending.pop(instance)
                point = f"{instance}:src negotiated"
            if instance != "video_switch":
                name = instance.rstrip("0123456789").removesuffix("-")
                if name not in created or (current and pad != "src"):
                    continue
                point = f"factory={name} {point}"
        else:
            continue
        summary = format_caps(caps)
        if summary and (point, summary) not in seen:
            seen.add((point, summary))
            print(f"srt-video {point} {summary}", file=sys.stderr)
            if len(seen) == 16:
                break
    if not seen:
        print("srt-video no matching caps observed", file=sys.stderr)
    if len(trace) > LIMIT or len(seen) == 16:
        print("srt-video observation limit reached", file=sys.stderr)


def capture(process: subprocess.Popen[str]) -> str:
    """Drain both pipes, even after the trace budget. Never spool raw debug data."""
    assert process.stdout and process.stderr
    streams = [process.stdout, process.stderr]
    output = bytearray()
    trace = bytearray()
    while streams:
        # A publisher inheriting stderr must not extend the libtest lifetime.
        ready, _, _ = select.select(streams, [], [], 0.1)
        for stream in ready:
            chunk = os.read(stream.fileno(), 65536)
            if not chunk:
                streams.remove(stream)
            elif stream is process.stdout:
                output.extend(chunk)
            elif len(trace) <= LIMIT:
                trace.extend(chunk[: LIMIT + 1 - len(trace)])
        if process.stdout not in streams and process.poll() is not None:
            break
    process.wait()
    report(bytes(trace), process.pid)
    return output.decode(process.stdout.encoding).replace("\r\n", "\n").replace("\r", "\n")
