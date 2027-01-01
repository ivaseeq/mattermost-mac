# Rust 1.99.1 libtest pretty output. A transcript line is public only if
# its entire shape is recognized.
/^test [a-zA-Z0-9_:]+ \.\.\. (ok|FAILED|ignored)$/ { print }
/^test result: (ok|FAILED)\. [0-9]+ passed; [0-9]+ failed; [0-9]+ ignored; [0-9]+ measured; [0-9]+ filtered out(; finished in [0-9]+\.[0-9][0-9]s)?$/ { print }
/^thread \047availability_and_custom_status_round_trip_independently_between_sessions\047( \([0-9]+\))? panicked at (slint-client\/)?(crates\/mm-client\/)?tests\/presence_live\.rs:[0-9]+:[0-9]+:$/ {
    sub(/^.*presence_live\.rs:/, "", $0)
    sub(/:$/, "", $0)
    print "Presence contract panic at presence_live.rs:" $0
}
/^Presence first write outcome: (ChangedBeforeWrite|Invalidated|Readback|RequestError)$/ { print }
