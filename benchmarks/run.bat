@echo off
rem Run every benchmark suite with the newest ling.exe and regenerate the SVGs.
rem   run.bat          best of 15 runs (5 for Panda3D)
rem   run.bat 3        quicker, noisier
rem ling-lang.org reads these files live, so results show up there on reload.
setlocal
cd /d "%~dp0"
set "REPS=%~1"
set "PANDA_REPS=%~1"
if "%REPS%"=="" set "REPS=15"
if "%PANDA_REPS%"=="" set "PANDA_REPS=5"
set "PYTHONIOENCODING=utf-8"
set "PYTHONDONTWRITEBYTECODE=1"

rem Newest build. While a running service locks target\release\ling.exe, cargo
rem leaves the fresh one in deps\. Set LING_BIN yourself to measure another.
if not defined LING_BIN for /f "usebackq delims=" %%F in (`powershell -NoProfile -Command "Get-Item ..\target\release\ling.exe, ..\target\release\deps\ling.exe -ErrorAction SilentlyContinue | Sort-Object @{e='LastWriteTime';Descending=$true}, {$_.FullName.Length} | Select-Object -First 1 -ExpandProperty FullName"`) do set "LING_BIN=%%F"
if not exist "%LING_BIN%" (
  echo No ling.exe found. Build it first: cargo build --release --bin ling
  exit /b 1
)
echo ling:   %LING_BIN%
"%LING_BIN%" --version

rem Prefer a Python that has Panda3D, so all suites use the same one.
set "PY="
for %%P in ("%USERPROFILE%\Miniconda3\python.exe" python.exe) do if not defined PY (
  %%P -c "import panda3d" >nul 2>nul && set "PY=%%~P"
)
set "PANDA=1"
if not defined PY (
  set "PY=python.exe"
  set "PANDA="
)
echo python: %PY%
echo.

set "FAILED="
"%PY%" run_benchmarks.py %REPS% || set "FAILED=1"
"%PY%" run_agc_benchmarks.py %REPS% || set "FAILED=1"
if defined PANDA (
  "%PY%" run_panda_benchmarks.py %PANDA_REPS% || set "FAILED=1"
) else (
  echo Panda3D suite skipped, old results kept: pip install panda3d
)
if defined FAILED (
  echo.
  echo A suite failed, see above.
  exit /b 1
)
echo.
echo Done: ling_benchmark.svg  agc_benchmark.svg  panda_benchmark.svg
