@echo off
cd /d "%~dp0"
if exist "gtavi-ytmusic-daemon.exe" (
    gtavi-ytmusic-daemon.exe %*
    goto :done
)
if exist "daemon\gtavi-ytmusic-daemon.exe" (
    daemon\gtavi-ytmusic-daemon.exe %*
    goto :done
)
set "SCRIPT=daemon\yt_music_daemon.py"
if not exist "%SCRIPT%" set "SCRIPT=yt_music_daemon.py"
where py >nul 2>&1
if %errorlevel%==0 (
    py -3 -u "%SCRIPT%" %*
) else (
    python -u "%SCRIPT%" %*
)
:done
pause
