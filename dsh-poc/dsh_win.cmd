@echo off
if exist "%USERPROFILE%\.lmstudio\.internal\utils\node.exe" (
  "%USERPROFILE%\.lmstudio\.internal\utils\node.exe" "%~dp0dsh_launcher.mjs" %*
) else (
  node "%~dp0dsh_launcher.mjs" %*
)
