@echo off
setlocal
set "HERE=%~dp0"
if "%HERE:~-1%"=="\" set "HERE=%HERE:~0,-1%"
if "%GRADLE_BIN%"=="" (
  echo GRADLE_BIN ^(the pinned Gradle^) required >&2
  exit /b 1
)
set "XTOOL_FIXTURE_CENTRAL_MIRROR=1"
python "%HERE%\..\..\integrations\kotlin-linux-apple\scripts\native_tool.py" gradle "%GRADLE_BIN%" -p "%HERE%" -Dorg.gradle.jvmargs=-Xmx2g -Pkotlin.native.disableCompilerDaemon=true -Pkotlin.native.jvmArgs=-Xmx4g %*
exit /b %errorlevel%
