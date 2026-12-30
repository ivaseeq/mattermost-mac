# Isolated macOS Slint pilot

Build from the pilot branch based on `787fa2e` on the designated macOS ARM64
builder. Use a separate target and artifact from the candidate ZIP.

```sh
cd slint-client
cargo build --locked --release --bin postroom --features native-pilot \
  --target-dir "$PILOT_TARGET"
```

Record the pilot executable SHA-256 on the builder. Transfer the binary to
private scratch and compare its SHA-256 to that record before running anything.
Run the following checks before using the pilot.

```sh
(
  set -eu
  test -n "$PILOT_SHA256"
  test "$(shasum -a 256 "$PILOT_EXE" | cut -d ' ' -f 1)" = "$PILOT_SHA256"
  python3 -I - "$PILOT_EXE" <<'PYTHON'
import sys
from pathlib import Path
binary = Path(sys.argv[1]).read_bytes()
if (b"--pilot-preflight" not in binary or b'"nativePilot":true' not in binary
    or b"io.github.ivaseeq.postroom.session.v1" in binary
    or b"io.github.ivaseeq.postroom.session.v2" in binary):
    raise SystemExit("Expected the pilot executable with no native session services.")
PYTHON
  "$PILOT_EXE" --pilot-preflight
)
```

Its stdout is one JSON record with
`nativePilot:true`, `privateData:true`, `keychain:false`, and
`crossProcessResume:false`. This exits before creating a window or starting a
controller. Never use a release ZIP executable as the pilot.

Confirm no other Postroom process is running. Use an already authorized console
and a disposable synthetic fixture served over HTTP on `127.0.0.1`. After
preflight, the pilot entry point is `"$PILOT_EXE" --native-pilot`. Enter only
fixture credentials and keep the run to the synthetic workspace. For the
draft-exit HTTP fixture, use read, thread and editor smoke checks; sending a
message is deliberately rejected by that fixture.

The pilot never uses the native V1 or V2 store. It keeps short-lived fixture
credentials in process memory and starts with a new private data directory on
each invocation. Its scope is native Slint UI and in-process behavior. It
provides no evidence for the packaged candidate, OS credential handling, or
cross-process draft recovery. The packaged draft-exit driver has separate
fresh-VM requirements.
