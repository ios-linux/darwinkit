@echo off
setlocal
python "%~dp0native_tool.py" %*
exit /b %errorlevel%
