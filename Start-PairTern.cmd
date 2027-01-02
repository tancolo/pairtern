@echo off
setlocal EnableExtensions DisableDelayedExpansion
for /f "tokens=2 delims=:" %%C in ('"%SystemRoot%\System32\chcp.com"') do set "previousCP=%%C"
"%SystemRoot%\System32\chcp.com" 65001 >nul
pushd "%~dp0" || goto failed
if not exist ".\pairtern.exe" goto missing

echo(
echo   PairTern  ^|  快速开始 / Quick start
echo(
echo   [1] 离线模拟 / Offline demo     .\pairtern.exe simulate flawed
echo   [2] 打开看板 / Open monitor     .\pairtern.exe monitor
echo(
echo   [3] 中文配置                    .\pairtern.exe setup --lang zh-CN
echo   [4] English setup               .\pairtern.exe setup --lang en
echo(
echo   [Q] 退出 / Quit
echo(
echo   首次体验请先选 1，再选 2。模拟中的 rejected 是预期结果。
echo   Try 1, then 2. The demo deliberately rejects a flawed result.
echo(
if /i "%~1"=="--help" goto done
:choose
"%SystemRoot%\System32\choice.exe" /c 1234Q /n /m "请选择 / Choose [1-4, Q] "
if errorlevel 5 goto done
if errorlevel 4 goto english
if errorlevel 3 goto chinese
if errorlevel 2 goto monitor
if not errorlevel 1 goto done
".\pairtern.exe" simulate flawed
goto again
:monitor
".\pairtern.exe" monitor
goto again
:chinese
".\pairtern.exe" setup --lang zh-CN
goto again
:english
".\pairtern.exe" setup --lang en
goto again

:again
echo(
echo   [1] 模拟 Demo   [2] 看板 Monitor   [3] 中文配置   [4] English setup   [Q] 退出
goto choose

:done
popd
if defined previousCP "%SystemRoot%\System32\chcp.com" %previousCP% >nul
exit /b 0

:missing
popd
:failed
echo 请完整解压 ZIP。 / Extract the whole ZIP alongside pairtern.exe.
pause
if defined previousCP "%SystemRoot%\System32\chcp.com" %previousCP% >nul
exit /b 1
