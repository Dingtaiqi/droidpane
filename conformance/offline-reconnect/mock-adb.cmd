@echo off
rem SPDX-License-Identifier: MIT OR Apache-2.0
setlocal EnableExtensions DisableDelayedExpansion
if not "%~1"=="-s" exit /b 79
if not "%~2"=="PANE_OFFLINE" exit /b 79
if "%~3"=="get-serialno" (
  echo PANE_OFFLINE
  exit /b 0
)
if "%~3"=="shell" (
  if "%~4"=="chmod" exit /b 0
  if "%~4"=="rm" exit /b 0
)
if "%~3"=="forward" (
  if "%~4"=="tcp:0" (
    echo %DP_FIXTURE_PORT%
    exit /b 0
  )
  if "%~4"=="--list" exit /b 0
  if "%~4"=="--remove" exit /b 0
)
exit /b 79
