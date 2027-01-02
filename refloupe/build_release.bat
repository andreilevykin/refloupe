@echo off
setlocal
cd /d "%~dp0"

echo ===================================================
echo   Building RefLoupe v1.3.4 (Windows x64 Release)
echo ===================================================

if exist "%USERPROFILE%\.cargo\bin\cargo.exe" (
    set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"
)

where cargo >nul 2>nul
if errorlevel 1 (
    echo [ERROR] Rust cargo.exe not found in PATH.
    echo Please install Rust from https://rustup.rs/ and reopen this script.
    pause
    exit /b 1
)

echo [1/3] Running unit tests in release profile...
cargo test --release
if errorlevel 1 (
    echo [ERROR] Unit tests failed.
    pause
    exit /b 1
)

echo [2/3] Compiling optimized refloupe.exe...
cargo build --release
if errorlevel 1 (
    echo [ERROR] Release compilation failed.
    pause
    exit /b 1
)

echo [3/3] Packaging portable bundle...
if not exist "dist\RefLoupe-Portable" mkdir "dist\RefLoupe-Portable"
copy /Y "target\release\refloupe.exe" "dist\RefLoupe-Portable\refloupe.exe" >nul
copy /Y "README.md" "dist\RefLoupe-Portable\README.md" >nul

echo.
echo [DONE] Ready executable:
echo   dist\RefLoupe-Portable\refloupe.exe
echo.
pause
