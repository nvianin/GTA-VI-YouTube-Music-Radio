@echo off
cd /d "%~dp0"
set "SCRIPT=daemon\yt_music_daemon.py"
if not exist "%SCRIPT%" set "SCRIPT=yt_music_daemon.py"
where py >nul 2>&1
if %errorlevel%==0 (
    py -3 -u "%SCRIPT%" %*
) else (
    python -u "%SCRIPT%" %*
)
pause
