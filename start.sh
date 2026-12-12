#!/usr/bin/env sh
cd "$(dirname "$0")" || exit 1

while true
do
    # A failed build leaves the previous pndc in target/, and running it anyway is what used to look
    # like "it did not rebuild": the change was never compiled, so the old code came back up. The
    # loop used to `cargo clean -p` before every build to make that impossible, which also threw
    # away incremental state and made every restart a full rebuild. Refusing to start after a
    # failed build keeps the guarantee and lets cargo reuse what has not changed.
    if ! cargo build --timings; then
        echo "start.sh: the build failed, so the previous pndc is not started; retrying in 30 seconds."
        sleep 30
        continue
    fi
    ./target/debug/pndc
    status=$?
    # EX_CONFIG. Pandora is not configured, and restarting cannot change that — it would only
    # reprint the same instructions until somebody notices.
    if [ "$status" -eq 78 ]; then
        echo "start.sh: Pandora needs configuring; run './target/debug/pndc --setup' and start again."
        exit 78
    fi
done
