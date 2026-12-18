@echo off
cd /d "%~dp0"
python -X utf8 apps\lab\room.py
if errorlevel 1 pause
