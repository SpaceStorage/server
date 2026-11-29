#!/usr/bin/env python3
"""Golden prompb fixtures for 021 T090, generated independently of the Rust codec.

This script is a small, self-contained protobuf wire encoder. It deliberately
shares no code with `crates/timeseries/src/prompb/` so that a bug in the Rust
encoder cannot hide by also being present here: the two are compared byte for
byte by the `t090_*` tests.

Run from anywhere:

    python3 crates/timeseries/tests/prompb/generate.py

It rewrites `write_request.hex`, `read_request.hex` and `read_response.hex` next
to itself. The `.hex` files are the committed artifacts; this script is the
reviewable recipe.

Wire-format notes (protobuf, proto3):

* a field is `tag = (field << 3) | wire_type`, then the payload
* `double` is wire type 1 (fixed64, little-endian IEEE-754 bits)
* `string`, `bytes` and nested messages are wire type 2 (varint length, bytes)
* `int64`, `enum`, `bool` are wire type 0 (varint, two's complement for < 0)
* `sint32`/`sint64` are wire type 0 (zigzag varint)
* repeated numerics are packed: one wire-type-2 field holding the concatenation
"""

import struct

VARINT = 0
FIXED64 = 1
LEN = 2


# --- primitives -------------------------------------------------------------


def varint(value):
    """Unsigned varint. Negative values are encoded two's complement, as int64."""
    if value < 0:
        value += 1 << 64
    out = bytearray()
    while value >= 0x80:
        out.append((value & 0x7F) | 0x80)
        value >>= 7
    out.append(value)
    return bytes(out)


def zigzag(value):
    """zigzag32/64: 0 -> 0, -1 -> 1, 1 -> 2, -2 -> 3."""
    return (value << 1) if value >= 0 else ((-value << 1) - 1)


def tag(field, wire_type):
    return varint((field << 3) | wire_type)


def f_varint(field, value):
    return tag(field, VARINT) + varint(value)


def f_sint(field, value):
    return tag(field, VARINT) + varint(zigzag(value))


def f_bool(field, value):
    return f_varint(field, 1 if value else 0)


def f_double(field, value):
    return tag(field, FIXED64) + struct.pack("<d", value)


def f_double_bits(field, bits):
    return tag(field, FIXED64) + struct.pack("<Q", bits)


def f_bytes(field, payload):
    return tag(field, LEN) + varint(len(payload)) + payload


def f_string(field, text):
    return f_bytes(field, text.encode("utf-8"))


def f_message(field, payload):
    return f_bytes(field, payload)


# --- prompb messages --------------------------------------------------------


def label(name, value):
    return f_string(1, name) + f_string(2, value)


def sample(value, timestamp):
    return f_double(1, value) + f_varint(2, timestamp)


def exemplar(labels, value, timestamp):
    out = b"".join(f_message(1, label(n, v)) for n, v in labels)
    out += f_double(2, value)
    out += f_varint(3, timestamp)
    return out


def time_series(labels, samples, exemplars=(), histograms=()):
    out = b"".join(f_message(1, label(n, v)) for n, v in labels)
    out += b"".join(f_message(2, sample(v, ts)) for v, ts in samples)
    out += b"".join(f_message(3, ex) for ex in exemplars)
    out += b"".join(f_message(4, h) for h in histograms)
    return out


def metadata(metric_type, family, help_text, unit):
    # field 3 (`type`) is omitted when it is the proto3 default, so it is written
    # unconditionally here because the fixture uses COUNTER = 1.
    out = f_varint(1, metric_type)
    out += f_string(2, family)
    out += f_string(4, help_text)
    out += f_string(5, unit)
    return out


def write_request(series, meta):
    return b"".join(f_message(1, s) for s in series) + b"".join(
        f_message(3, m) for m in meta
    )


def label_matcher(matcher_type, name, value):
    out = b""
    if matcher_type != 0:  # EQ is the proto3 default and is not emitted
        out += f_varint(1, matcher_type)
    out += f_string(2, name)
    out += f_string(3, value)
    return out


def read_hints(step_ms):
    return f_varint(1, step_ms)


def query(start_ms, end_ms, matchers, hints):
    out = f_varint(1, start_ms) + f_varint(2, end_ms)
    out += b"".join(f_message(3, m) for m in matchers)
    if hints is not None:
        out += f_message(4, hints)
    return out


def read_request(queries, accepted):
    out = b"".join(f_message(1, q) for q in queries)
    if accepted:
        packed = b"".join(varint(t) for t in accepted)
        out += f_bytes(2, packed)
    return out


def query_result(series):
    return b"".join(f_message(1, s) for s in series)


def read_response(results):
    return b"".join(f_message(1, r) for r in results)


# --- fixtures ---------------------------------------------------------------

T0 = 1_704_067_200_000  # 2024-01-01T00:00:00Z
T1 = 1_704_067_210_000
T2 = 1_704_067_220_000

STALE_NAN_BITS = 0x7FF0000000000002  # prometheus stale marker, pinned by 021

MATCHER_EQ = 0
MATCHER_RE = 2
METADATA_COUNTER = 1


def build_write_request():
    series = [
        time_series(
            labels=[
                ("__name__", "http_requests_total"),
                ("host", "h1"),
                ("job", "api"),
            ],
            samples=[(1.5, T0), (2.25, T1)],
            exemplars=[exemplar([("trace_id", "abc")], 2.25, T1)],
        ),
        time_series(
            labels=[("__name__", "up"), ("job", "node")],
            samples=[(1.0, T0)],
        ),
    ]
    meta = [metadata(METADATA_COUNTER, "http_requests_total", "Total requests", "requests")]
    return write_request(series, meta)


def build_read_request():
    queries = [
        query(
            T0,
            T0 + 60_000,
            [
                label_matcher(MATCHER_EQ, "__name__", "http_requests_total"),
                label_matcher(MATCHER_RE, "host", "h1|h2"),
            ],
            read_hints(10_000),
        )
    ]
    return read_request(queries, accepted=[0])  # SAMPLES


def build_read_response():
    series = time_series(
        labels=[("__name__", "http_requests_total"), ("host", "h1")],
        samples=[(1.5, T0), (2.25, T1)],
    )
    # The stale marker keeps its exact bit pattern; it is not a plain NaN.
    series += f_message(
        2,
        f_double_bits(1, STALE_NAN_BITS) + f_varint(2, T2),
    )
    return read_response([query_result([series])])


FIXTURES = {
    "write_request.hex": build_write_request(),
    "read_request.hex": build_read_request(),
    "read_response.hex": build_read_response(),
}

HEADERS = {
    "write_request.hex": [
        "prompb WriteRequest (021 T090) — 2 series, 1 exemplar, 1 metadata entry.",
        "Generated by generate.py; do not hand-edit.",
    ],
    "read_request.hex": [
        "prompb ReadRequest (021 T090) — 1 query, EQ + RE matcher, step hint 10s,",
        "accepted response type SAMPLES.",
        "Generated by generate.py; do not hand-edit.",
    ],
    "read_response.hex": [
        "prompb ReadResponse (021 T090) — 1 series, 2 float samples and the",
        "stale marker 0x7ff0000000000002.",
        "Generated by generate.py; do not hand-edit.",
    ],
}


def render(payload, header):
    lines = [f"# {line}" for line in header]
    per_line = 16
    for offset in range(0, len(payload), per_line):
        chunk = payload[offset : offset + per_line]
        lines.append(" ".join(f"{byte:02x}" for byte in chunk))
    return "\n".join(lines) + "\n"


def main():
    import os

    here = os.path.dirname(os.path.abspath(__file__))
    for name, payload in FIXTURES.items():
        path = os.path.join(here, name)
        with open(path, "w", encoding="utf-8") as handle:
            handle.write(render(payload, HEADERS[name]))
        print(f"wrote {name}: {len(payload)} bytes")


if __name__ == "__main__":
    main()
