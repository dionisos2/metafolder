#!/usr/bin/env bash
# The PowerShell below is single-quoted on purpose: its $ are its own.
# shellcheck disable=SC2016
#
# What `make install` and `make uninstall` do on Windows beyond copying the
# programs (doc "Installing on Windows"), under Git Bash:
#
#   windows-install.sh stop BINDIR                 # before the programs are replaced
#   windows-install.sh register BINDIR [ARG...]    # after: the logon task, the PATH
#   windows-install.sh unregister BINDIR           # before they are removed
#
# The daemon starts with the user's session by a logon task of the Task
# Scheduler, run as the user, which starts BINDIR's metafolder-daemon-background
# (no console window, the log in %LOCALAPPDATA%\metafolder\daemon.log); ARGs go
# to the daemon. `register` starts it at once. BINDIR goes on the user's PATH if
# it is not there, and comes off at `unregister` only if `register` put it
# there (BINDIR/.metafolder-path-added), never an entry the user made.
#
# MF_LOGON_TASK names the task (metafolder-daemon); POWERSHELL the program
# (powershell.exe, Windows PowerShell, on every Windows).

set -euo pipefail

task=${MF_LOGON_TASK:-metafolder-daemon}
powershell=${POWERSHELL:-powershell.exe}

usage() { echo "usage: $0 stop|register|unregister BINDIR [DAEMON ARG...]" >&2; exit 2; }
[ $# -ge 2 ] || usage
op=$1 bindir=$2
shift 2
case $op in stop|register|unregister) ;; *) usage ;; esac

winbin=$(cygpath -w "$bindir")
marker="$bindir/.metafolder-path-added"

# ps <operation> <script>: the script, opened by a line naming the operation,
# with the paths in the environment rather than quoted into its text.
ps() {
    MF_TASK=$task MF_BIN=$winbin "$powershell" -NoProfile -NonInteractive \
        -ExecutionPolicy Bypass -Command "# metafolder: $1
\$ErrorActionPreference = 'Stop'
$2"
}

# The task ended, and the daemon it ran gone: Windows keeps a running
# program's file from being replaced or deleted.
stop() {
    ps stop '
if (Get-ScheduledTask -TaskName $env:MF_TASK -ErrorAction SilentlyContinue) {
    Stop-ScheduledTask -TaskName $env:MF_TASK
}
$daemon = Join-Path $env:MF_BIN "metafolder-daemon.exe"
Get-Process metafolder-daemon, metafolder-daemon-background -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -and (Split-Path $_.Path) -eq $env:MF_BIN } |
    Wait-Process -Timeout 20'
}

register() {
    local args="" a
    for a in "$@"; do args+="${args:+ }\"$a\""; done
    MF_EXE="$winbin\\metafolder-daemon-background.exe" MF_ARGS=$args ps register '
$user = "$env:USERDOMAIN\$env:USERNAME"
$action = if ($env:MF_ARGS) {
    New-ScheduledTaskAction -Execute $env:MF_EXE -Argument $env:MF_ARGS
} else {
    New-ScheduledTaskAction -Execute $env:MF_EXE
}
# At the logon of this user only, as this user, without raised rights; never
# stopped after three days (the default limit), nor on battery.
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $user
$principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Limited
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -MultipleInstances IgnoreNew
Register-ScheduledTask -TaskName $env:MF_TASK -Action $action -Trigger $trigger `
    -Principal $principal -Settings $settings -Force `
    -Description "metafolder: the daemon, for the session of this user" | Out-Null'

    # 10: already there. The value is read unexpanded and written back as it
    # was (REG_EXPAND_SZ), so that a %VARIABLE% in it stays one.
    local rc=0
    ps add-path '
$key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
$raw = $key.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
$entries = @($raw -split ";" | Where-Object { $_ })
if ($entries | Where-Object { $_.TrimEnd("\") -eq $env:MF_BIN.TrimEnd("\") }) { exit 10 }
$key.SetValue("Path", (($entries + $env:MF_BIN) -join ";"), [Microsoft.Win32.RegistryValueKind]::ExpandString)
# Setting a variable through .NET tells running programs the environment changed.
[Environment]::SetEnvironmentVariable("METAFOLDER_PATH_CHANGED", $null, "User")' || rc=$?
    case $rc in
        0) : >"$marker"; echo "added $winbin to your PATH (new terminals see it)" ;;
        10) ;;
        *) return "$rc" ;;
    esac

    ps start 'Start-ScheduledTask -TaskName $env:MF_TASK'
    echo "logon task '$task' registered and started: the daemon runs with your session"
}

unregister() {
    stop
    ps unregister '
if (Get-ScheduledTask -TaskName $env:MF_TASK -ErrorAction SilentlyContinue) {
    Unregister-ScheduledTask -TaskName $env:MF_TASK -Confirm:$false
}'
    if [ -e "$marker" ]; then
        ps remove-path '
$key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
$raw = $key.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
$entries = @($raw -split ";" | Where-Object { $_ -and $_.TrimEnd("\") -ne $env:MF_BIN.TrimEnd("\") })
$key.SetValue("Path", ($entries -join ";"), [Microsoft.Win32.RegistryValueKind]::ExpandString)
[Environment]::SetEnvironmentVariable("METAFOLDER_PATH_CHANGED", $null, "User")'
        rm -f "$marker"
        echo "removed $winbin from your PATH"
    fi
    echo "logon task '$task' removed"
}

"$op" "$@"
