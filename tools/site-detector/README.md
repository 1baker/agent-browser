# Local site detector

The detector sends text to local Ollama. Its HTTP response contains UTF-8 byte
ranges and entity kinds. Well-formed entries can yield spans even when another
entry in the same list is malformed. The detector counts malformed entries as
`skipped`, maps unknown kinds to `other`, and emits no span for a string that
doesn't occur verbatim. An empty entity list is valid.

Success logs contain `spans`, `skipped`, and `latency_ms`. If the model returns
an empty object (`{}`), the detector returns zero spans and adds `empty_object=1`
to the success log. Other objects must contain an `entities` list. Upstream failures
return an empty body with HTTP 502 (`upstream_error`) or HTTP 504
(`upstream_timeout`). The adapter waits up to 4.5 seconds for an upstream HTTP
operation. The Rust screenshot client has a 5-second per-request budget so it
can receive the adapter's timeout response. The service log adds a fixed reason:

| Reason | Failure |
| --- | --- |
| `upstream_status_<code>` | Ollama returned a non-200 HTTP status |
| `upstream_size` | The upstream body or serialized detector response exceeded the size limit |
| `upstream_json` | The upstream body or model content failed JSON decoding |
| `invalid_reply` | The decoded Ollama envelope or model entity list had the wrong shape |
| `upstream_conn` | The upstream connection or HTTP protocol failed |
| `upstream_timeout` | The upstream request timed out |

## One-shot diagnostic

With a local Ollama endpoint and synthetic input, run:

```sh
printf '%s\n' '[person] met [org] at [place].' | python3 tools/site-detector/site_detector.py --diagnose-stdin
```

In plain English: The command sends one synthetic sample to local Ollama without
starting a detector listener. Standard output shows only span and skip counts
on success, or a reason on failure. A failure exits with status 2. Input is
limited to 1 MiB of UTF-8. Invalid input reports `invalid_request` or
`request_too_large` before any Ollama call.

Run the source suite with `SITE_DETECTOR_LIVE` unset and a disposable home
using `python3 -m unittest discover tools/site-detector -v`. The live opt-in
test requires `SITE_DETECTOR_LIVE=1` and a local Ollama model.
