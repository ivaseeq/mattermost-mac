#!/usr/bin/env bash
set -euo pipefail

stage=setup
trap 'printf "Diagnostic Quit failed at %s.\n" "$stage" >&2' ERR
umask 077
scratch="$RUNNER_TEMP/postroom-draft-exit"
source="$scratch/source"
input="$scratch/original-harness"
generated="$scratch/generated-harness"
repo=https://github.com/ivaseeq/mattermost-mac.git
harness_base=89decb5531286d7ffcd92bbc782b0ec7acc02d2f
diagnostic_commit=64d3190e726fadc745168500017f49bca09b233d
diagnostic_tree=1528038070c6e37f942ec700e7a34ebb28b45385
patch_sha=3e281560e3d4e0786b412a6e655dde0c9556afcee7e7394766a17c1284e85444
patch="$GITHUB_WORKSPACE/slint-client/e2e/quit-timeline-source.patch"
filter="$GITHUB_WORKSPACE/slint-client/e2e/quit-timeline-receipt.jq"
digest() { shasum -a 256 "$1" | cut -d ' ' -f1; }

[[ "$DRAFT_EXIT_CASE" == quit-channel && "$RUNNER_ENVIRONMENT" == github-hosted &&
   "$RUNNER_OS" == macOS && "$RUNNER_ARCH" == ARM64 && -f "$scratch/console.json" ]]
harness_sha=$(git rev-parse HEAD)
[[ "$harness_sha" == "$GITHUB_SHA" && "$harness_sha" =~ ^[0-9a-f]{40}$ ]]
confirmed_uid=$(jq -er '.uid | numbers | tostring' "$scratch/console.json")
confirmed_home=$(jq -er '.home | strings' "$scratch/console.json")
exec 3>&2 2>"$scratch/diagnostic.log"
trap 'printf "Diagnostic Quit failed at %s.\n" "$stage" >&3' ERR

stage=source
[[ "$PACKAGE_HEAD" == d56caf4043c184b5b5e80be92ed0e025190182ce &&
   "$PACKAGE_TREE" == fc8c79f26b0152621b470dd2c52ab1954d8df30b &&
   $(digest "$patch") == "$patch_sha" ]]
git init --quiet "$source"
GIT_TERMINAL_PROMPT=0 git -C "$source" fetch --quiet --no-tags --depth=1 "$repo" "$PACKAGE_HEAD"
[[ $(git -C "$source" rev-parse FETCH_HEAD) == "$PACKAGE_HEAD" &&
   $(git -C "$source" rev-parse 'FETCH_HEAD^{tree}') == "$PACKAGE_TREE" ]]
git -C "$source" checkout --quiet --detach "$PACKAGE_HEAD"
git -C "$source" apply --index --unidiff-zero "$patch"
[[ $(git -C "$source" write-tree) == "$diagnostic_tree" ]]
git -C "$source" diff --quiet
[[ -z $(git -C "$source" ls-files --others --exclude-standard) ]]

stage=driver_inputs
GIT_TERMINAL_PROMPT=0 git -C "$source" fetch --quiet --no-tags --depth=1 "$repo" "$harness_base"
[[ $(git -C "$source" rev-parse FETCH_HEAD) == "$harness_base" ]]
mkdir "$input"
for name in macos.swift run_draft_exit.py draft_exit_fixture.py loopback_gate.py; do
    git -C "$source" show "$harness_base:slint-client/e2e/$name" >"$input/$name"
done
# The preparer checks SHA-256 for all four original files before generating anything.
python3 -IB "$source/slint-client/e2e/prepare_quit_timeline_driver.py" "$input" "$generated"

stage=driver_build
driver="$scratch/postroom-e2e"
swiftc -parse-as-library "$generated/macos.swift" -o "$driver" >"$scratch/driver-build.log" 2>&1
driver_sha=$(digest "$driver")
stage=console_ax_preflight
MM_TEST_DRAFT_EXIT_UID="$confirmed_uid" MM_TEST_DRAFT_EXIT_HOME="$confirmed_home" \
    "$driver" --draft-exit-preflight 2>"$scratch/preflight.log" |
    jq -e '.consoleAndAXReady == true and .graphicsSessionMatchesConsole == true' >/dev/null

stage=diagnostic_build
export RUSTUP_HOME="$scratch/rustup" CARGO_HOME="$scratch/cargo"
export CARGO_TARGET_DIR="$scratch/target"
(
    cd "$source/slint-client"
    rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal
    cargo build --release --locked --bin postroom --features quit-timeline-diagnostic
    ./scripts/package-macos "$CARGO_TARGET_DIR/release/postroom"
) >"$scratch/app-build.log" 2>&1
stage=diagnostic_package
packages=("$source"/slint-client/dist/Postroom-*-macos-arm64.zip)
[[ ${#packages[@]} == 1 && -f "${packages[0]}" ]]
archive_sha=$(digest "${packages[0]}")
mkdir "$scratch/bundle"
ditto -x -k "${packages[0]}" "$scratch/bundle" >>"$scratch/app-build.log" 2>&1
app="$scratch/bundle/Postroom.app"
codesign --verify --deep --strict "$app"
executable="$app/Contents/MacOS/postroom"
[[ $(lipo -archs "$executable") == arm64 ]]
executable_sha=$(digest "$executable")

stage=native_receipt
status=0
python3 -EB "$generated/run_draft_exit.py" --scenario quit-channel --quit-timeline \
    --app "$app" --driver "$driver" --relay "$generated/loopback_gate.py" \
    --expected-executable-sha256 "$executable_sha" --expected-driver-sha256 "$driver_sha" \
    --summary "$scratch/evidence.jsonl" --confirm-disposable-arm64-vm \
    --confirmed-uid "$confirmed_uid" --confirmed-home "$confirmed_home" \
    >"$scratch/diagnostic-run.log" 2>&1 || status=$?
[[ "$status" == 0 || "$status" == 4 ]]
jq -ecs -f "$filter" --argjson status "$status" --arg driver "$driver_sha" \
    --arg executable "$executable_sha" --arg archive "$archive_sha" \
    --arg source "$PACKAGE_HEAD" --arg sourceTree "$PACKAGE_TREE" \
    --arg diagnostic "$diagnostic_commit" --arg diagnosticTree "$diagnostic_tree" \
    --arg patch "$patch_sha" --arg harness "$harness_sha" --arg harnessBase "$harness_base" \
    "$scratch/evidence.jsonl" >"$scratch/verified-evidence.json"
{
    printf '%s\n' '### Diagnostic channel Quit' '```json'
    cat "$scratch/verified-evidence.json"
    printf '%s\n' '```'
} >>"$GITHUB_STEP_SUMMARY"
cat "$scratch/verified-evidence.json"
exit "$status"
