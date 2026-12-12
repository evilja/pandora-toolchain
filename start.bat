pushd %~dp0

:loop
rem A failed build leaves the previous pndc.exe in target\ (on Windows, often because a tool from
rem the last run still holds its .exe open), and starting it anyway looks like "it did not rebuild".
rem Refusing to start after a failed build replaces the old `cargo clean -p`, which forced a full
rem rebuild on every restart.
cargo build --timings
if errorlevel 1 (
    echo start.bat: the build failed, so the previous pndc is not started; retrying in 30 seconds.
    timeout /t 30 /nobreak >nul
    goto loop
)
target\debug\pndc.exe
goto loop
