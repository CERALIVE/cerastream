# Custom composition geometry [EXISTS; host recorder verified]

The six presets retain their existing arithmetic. The additional `custom`
layout requires `composition.rect = { x, y, width, height }`, expressed as
fractions of the output frame. Each value must be finite and nonnegative;
`x + width` and `y + height` must not exceed 1. Each side must be at least
`COMPOSITION_RECT_MIN` (0.125). Validation returns typed ParamsInvalid tokens:
`composition-rect-missing`, `composition-rect-unexpected` (rect with a preset),
or `composition-rect-range`.

For an output W by H, positions and sizes floor to even pixels. Sizes have a
two-pixel minimum and clamp to the remaining frame. For example, x = 0.333
on a 1920-wide output yields xpos = 638. Custom layout reads both pads:
sink_0 is always (0, 0, W, H), and sink_1 receives the secondary rectangle.
The builder initializes the pad properties when requesting each pad, before
capture starts. Rejoin targets retain both rectangles.

Live changes use the existing composition transaction and recorder. Entering
custom writes both rectangles before layout. A custom-to-custom update writes
width = min(old, new), height = min(old, new), new xpos, new ypos, new width,
then new height. Each intermediate rectangle remains even and inside the frame.
Returning to a preset writes only layout when alpha is unchanged. Alpha changes
and secondary rebinds retain their existing paths. Applied changes update the
stored start params, so reconnects retain the rectangle.

The composition-geometry catalog token is advertised only when composition is
available and a separate trial finds the custom layout nick and sink-pad xpos.
A composition-only readiness fixture does not prove geometry. The nine
existing capability snapshots therefore stay unchanged.

Tests exercise the compositor only through the property recorder. No
rgacompositor plugin or RK3588 board is available on the host. Pad-property
application and rendered output on hardware remain unqualified. The geometry
wire types first shipped in published package `2026.11.1` (schema `0.23.0`);
consumers need schema `0.23.0` or later before using them.
