"""Test oracle: expand installed PCM definitions without opening a PCM or loading user hooks."""

import ctypes as c
import json
import re
from pathlib import Path

alsa = c.CDLL("libasound.so.2")
root = c.c_void_p()
share = Path("/usr/share/alsa")
# Exclude card enumeration, user configuration and all other top-level hooks.
stock = (share / "alsa.conf").read_text(encoding="utf-8")
config = stock[stock.index("defaults.namehint.showall") : stock.index("ctl.default")]
wrappers = ["plug"]
plugins = ("upmix", "vdownmix", "a52", "lavrate", "samplerate", "speexrate", "speex")
card_pcms = {"hw", "plughw", "sysdefault", "spdif", "a52", "usbstream"}
# Read card-dependent templates for their argument layout only. Expanding
# their card hooks would require access to the machine's sound devices.
for path in (share / "pcm").glob("*.conf"):
    card_pcms.update(
        re.findall(
            r"pcm\.!?(\w+)\s*\{\s*@args\s*\[\s*CARD\b",
            path.read_text(encoding="utf-8"),
        )
    )
for path in sorted((share / "alsa.conf.d").glob("*.conf")):
    text = path.read_text(encoding="utf-8")
    if any(
        f"pcm.{name} " in text for name in ("usbstream", "pipewire", "pulse", "oss")
    ):
        config += "\n" + text
    for plugin in plugins:
        if f"pcm.{plugin} " in text:
            config += "\n" + text
            wrappers.append(plugin)
encoded = config.encode()
status = alsa.snd_config_load_string(c.byref(root), encoded, c.c_size_t(len(encoded)))
if status != 0:
    raise RuntimeError(f"PCM test configuration failed: {status}")


def field(node: c.c_void_p, key: bytes) -> bytes | None:
    child = c.c_void_p()
    value = c.c_char_p()
    if alsa.snd_config_search(node, key, c.byref(child)) < 0:
        return None
    if alsa.snd_config_get_string(child, c.byref(value)) < 0:
        return None
    return value.value


def writer(name: bytes) -> bool:
    """Follow the expanded slave, not the original spelling of the argument."""
    for _ in range(5):
        node = c.c_void_p()
        if alsa.snd_config_search_definition(root, b"pcm", name, c.byref(node)) < 0:
            return False
        try:
            if field(node, b"type") == b"file":
                return True
            slave = field(node, b"slave.pcm") or field(node, b"slavepcm")
            if not slave:
                return False
            name = slave
        finally:
            alsa.snd_config_delete(node)
    raise AssertionError("unexpected PCM nesting")


def variants() -> set[str]:
    cases: set[str] = set()
    for prefix in ("", "pcm."):
        for leaf in ("file:sample", "tee:null,sample", "hw:0"):
            target = prefix + leaf
            cases.add(target)
            for plugin in wrappers:
                for quote in ("", "'", '"'):
                    for key in ("", "SLAVE=", "SLAVE= "):
                        value = f"{key}{quote}{target}{quote}"
                        cases.add(f"{plugin}:{value}")
                        cases.add(f"pcm.{plugin}:{value}")
                        cases.add(f"plug:{plugin}:{value}")
                        cases.add(f'plug:"{plugin}:{value}"')
    return cases


def literal_variants() -> set[str]:
    cases: set[str] = set()
    for value in ("file", "tee"):
        for plugin in card_pcms | {"cards.USB-Audio.pcm.front.0", "cards.pcm.front"}:
            for quoted in (value, f"'{value}'", f'"{value}"'):
                cases.add(f"{plugin}:CARD={quoted}")
                cases.add(f"{plugin}:{quoted}")
                cases.add(f"pcm.{plugin}:{quoted}")
            cases.add(f'plug:"{plugin}:CARD={value}"')
        for plugin in ("hw", "plughw"):
            cases.add(f"{plugin}:{value},0")
            cases.add(f"{plugin}:CARD={value},DEV=0")
            cases.add(f"{plugin}:DEV=0,CARD={value},SUBDEV=-1")
            node = c.c_void_p()
            name = f"{plugin}:CARD={value},DEV=0".encode()
            if alsa.snd_config_search_definition(root, b"pcm", name, c.byref(node)) < 0:
                raise AssertionError(name)
            try:
                key = b"card" if plugin == "hw" else b"slave.pcm.card"
                if field(node, key) != value.encode():
                    raise AssertionError(name)
            finally:
                alsa.snd_config_delete(node)
        for prefix in (
            "pipewire:NODE=",
            "pipewire:SERVER=",
            "pipewire:ROLE=",
            "pipewire:FORMAT=",
            "pipewire:local,",
            "pulse:",
            "pulse:DEVICE=",
            "oss:",
            "oss:DEVICE=",
            "samplerate:CONVERTER=",
            "samplerate:null,48000,",
            "shm:SOCKET=",
        ):
            cases.add(prefix + value)
        cases.add(f"shm:{value},null")
    return cases


try:
    results = {name: writer(name.encode()) for name in sorted(variants())}
    for wrapper in wrappers:
        if not results[f"{wrapper}:SLAVE=file:sample"]:
            raise AssertionError(f"no file writer witness for {wrapper}")
    literals = {name: writer(name.encode()) for name in sorted(literal_variants())}
    print(json.dumps([results, literals]))
finally:
    alsa.snd_config_delete(root)
