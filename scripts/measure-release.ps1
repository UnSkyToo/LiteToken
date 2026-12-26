#requires -Version 7.2
# Run on an interactive Windows desktop with a dedicated synthetic fixture.
# Example: .\scripts\measure-release.ps1 -Exe C:\Build\LiteToken.exe -LocalData C:\Fixtures\Run1
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$LocalData,
    [ValidateRange(1, 3600)][int]$Seconds = 60,
    [ValidateRange(0, 600)][int]$SettleSeconds = 32,
    [ValidateRange(1, 3600)][int]$SyncTimeoutSeconds = 300,
    [switch]$ExerciseDesktop,
    [switch]$IncludeSamples,
    [ValidateSet('1', '1.5', '2')][string]$TestScale
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Resolve-LocalPath([string]$Path) {
    if ($Path -notmatch '^[a-z]:[\\/]' -or $Path.Substring(2).Contains(':') -or
        $Path -match '[. ]([\\/]|$)') {
        throw "Expected an absolute local path without relative components: $Path"
    }
    [IO.Path]::TrimEndingDirectorySeparator([IO.Path]::GetFullPath($Path))
}

function Assert-SyntheticData([string]$Root) {
    if (!(Test-Path -LiteralPath $Root -PathType Container) -or
        $Root -eq [IO.Path]::GetPathRoot($Root)) { throw 'Provide a dedicated fixture directory.' }
    foreach ($real in @($env:LOCALAPPDATA, [Environment]::GetFolderPath('LocalApplicationData'))) {
        if ($real -and $Root -eq [IO.Path]::TrimEndingDirectorySeparator([IO.Path]::GetFullPath($real))) {
            throw 'Refusing to use the real LOCALAPPDATA.'
        }
    }
    for ($dir = [IO.DirectoryInfo]::new($Root); $dir; $dir = $dir.Parent) {
        if ($dir.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Linked directory: $dir" }
    }
    if (Get-ChildItem -LiteralPath $Root -Recurse -Force -Attributes ReparsePoint | Select-Object -First 1) {
        throw 'The fixture must not contain links or junctions.'
    }
    $file = Join-Path $Root 'LiteToken\settings.json'
    $document = [Text.Json.JsonDocument]::Parse([IO.File]::ReadAllText($file))
    try {
        # Use exact, case-sensitive keys, just as the Rust settings reader does.
        $paths = $document.RootElement.GetProperty('paths')
        foreach ($name in 'claude', 'codex', 'opencode', 'gemini', 'antigravity') {
            $raw = $paths.GetProperty($name).GetString()
            if ([string]::IsNullOrWhiteSpace($raw)) { throw "Missing explicit source: $name" }
            $path = Resolve-LocalPath $raw.Trim()
            if (!$path.StartsWith($Root + '\', [StringComparison]::OrdinalIgnoreCase)) {
                throw "Source outside fixture: $name"
            }
        }
    } finally {
        $document.Dispose()
    }
}

if (!$IsWindows) { throw 'Requires Windows.' }
$Exe = Resolve-LocalPath $Exe
$LocalData = Resolve-LocalPath $LocalData
if ([IO.Path]::GetFileName($Exe) -ne 'LiteToken.exe' -or ![IO.File]::Exists($Exe)) {
    throw 'Provide the absolute path of the built LiteToken.exe.'
}
Assert-SyntheticData $LocalData

if (!('LiteTokenProbe' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Diagnostics;
using System.Runtime.InteropServices;
public static class LiteTokenProbe {
    [DllImport("user32.dll", CharSet=CharSet.Unicode, ExactSpelling=true)]
    static extern IntPtr FindWindowExW(IntPtr parent, IntPtr after, string cls, string title);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out int pid);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] static extern IntPtr GetWindow(IntPtr window, uint command);
    [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr window, uint msg, IntPtr wp, IntPtr lp);
    [DllImport("user32.dll")] static extern bool SetWindowPos(IntPtr w, IntPtr after, int x, int y, int width, int height, uint flags);
    [DllImport("user32.dll")] static extern int GetSystemMetrics(int index);
    [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr w);
    [DllImport("user32.dll")] static extern IntPtr MonitorFromWindow(IntPtr w, uint flags);
    [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr w, out Rect rect);
    [DllImport("user32.dll", CharSet=CharSet.Unicode, ExactSpelling=true)]
    static extern uint RegisterWindowMessageW(string message);
    [DllImport("shell32.dll")] static extern int Shell_NotifyIconGetRect(ref IconId icon, out Rect rect);
    [StructLayout(LayoutKind.Sequential)]
    struct Rect { public int Left, Top, Right, Bottom; }
    [StructLayout(LayoutKind.Sequential)]
    struct IconId { public uint Size; public IntPtr Owner; public uint Id; public Guid Guid; }

    static bool Owned(Process child, IntPtr w) {
        return w != IntPtr.Zero && GetWindowThreadProcessId(w, out int pid) != 0 && pid == child.Id && !child.HasExited;
    }
    public static IntPtr Find(Process child, string role) {
        string cls = role == "Owner" ? "LiteToken.Desktop.Owner.v1" : null;
        string title = role == "Main" ? "LiteToken" : null;
        // The popup title is localized. Identify it by its tray owner (GW_OWNER).
        IntPtr owner = role == "Quick" ? Find(child, "Owner") : IntPtr.Zero;
        if (role == "Quick" && owner == IntPtr.Zero) return IntPtr.Zero;
        IntPtr w = IntPtr.Zero;
        while ((w = FindWindowExW(IntPtr.Zero, w, cls, title)) != IntPtr.Zero)
            if (Owned(child, w) && (cls != null || IsWindowVisible(w))
                && (role != "Quick" || GetWindow(w, 4) == owner)) return w;
        return IntPtr.Zero;
    }
    public static void MoveOffscreen(Process child, IntPtr w) {
        // SM_XVIRTUALSCREEN, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE
        if (!Owned(child, w) || !SetWindowPos(w, IntPtr.Zero, GetSystemMetrics(76)-8192, 0, 0, 0, 0x15))
            throw new InvalidOperationException("Cannot move measured window.");
    }
    public static void Post(Process child, uint msg, IntPtr wp, IntPtr lp) {
        IntPtr owner = Find(child, "Owner");
        if (!Owned(child, owner) || !PostMessageW(owner, msg, wp, lp))
            throw new InvalidOperationException("Cannot message measured owner.");
    }
    public static long Place(Process child, IntPtr w, int left, int top) {
        // Move only our test window. HWND_BOTTOM, SWP_NOSIZE | SWP_NOACTIVATE.
        if (!Owned(child, w) || !SetWindowPos(w, new IntPtr(1), left, top, 0, 0, 0x11))
            throw new InvalidOperationException("Cannot exercise monitor.");
        return MonitorFromWindow(w, 0).ToInt64();
    }
    public static string Size(Process child, IntPtr w) {
        Rect r;
        if (!Owned(child, w) || !GetWindowRect(w, out r) || r.Right <= r.Left || r.Bottom <= r.Top)
            throw new InvalidOperationException("Invalid test window.");
        return (r.Right - r.Left) + "x" + (r.Bottom - r.Top);
    }
    public static void NotifyTaskbarCreated(Process child) {
        // Exercise the Explorer notification without restarting the shell
        // or broadcasting a message to the user's other applications.
        uint msg = RegisterWindowMessageW("TaskbarCreated");
        if (msg == 0) throw new InvalidOperationException("Cannot register TaskbarCreated.");
        Post(child, msg, IntPtr.Zero, IntPtr.Zero);
    }
    public static bool HasTrayIcon(Process child) {
        var id = new IconId { Size = (uint)Marshal.SizeOf<IconId>(), Owner = Find(child, "Owner"), Id = 1 };
        Rect rect;
        return Owned(child, id.Owner) && Shell_NotifyIconGetRect(ref id, out rect) >= 0;
    }
}
'@
}

function Wait-ProbeState([string]$Description, [scriptblock]$Ready, [int]$Timeout = 15, [int]$PollMs = 50) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {
        if ($child.HasExited) { throw "LiteToken exited while waiting for $Description." }
        if (& $Ready) { return }
        Start-Sleep -Milliseconds $PollMs
    } while ($clock.Elapsed.TotalSeconds -lt $Timeout)
    throw "Timed out waiting for $Description (PID $($child.Id))."
}

function Measure-IdleUsage([string]$Phase, [int]$Count = $Seconds) {
    $child.Refresh()
    $startCpu = $child.TotalProcessorTime
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $maxBytes = 0L
    $maxPrivate = 0L
    $lastCpu = $startCpu
    $lastTime = 0.0
    for ($i = 0; $i -lt $Count; $i++) {
        if ($child.WaitForExit(1000)) { throw 'LiteToken exited while sampling.' }
        $child.Refresh()
        $maxBytes = [Math]::Max($maxBytes, $child.WorkingSet64)
        $maxPrivate = [Math]::Max($maxPrivate, $child.PrivateMemorySize64)
        if ($IncludeSamples) {
            $now = $clock.Elapsed.TotalSeconds
            $cpu = $child.TotalProcessorTime
            $samples.Add([pscustomobject]@{
                Phase = $Phase
                SecondsSinceStart = [Math]::Round($timer.Elapsed.TotalSeconds, 3)
                WorkingSetMiB = [Math]::Round($child.WorkingSet64 / 1MB, 3)
                PrivateCommitMiB = [Math]::Round($child.PrivateMemorySize64 / 1MB, 3)
                SingleCoreCpuPercent = [Math]::Round(100 * ($cpu - $lastCpu).TotalSeconds / ($now - $lastTime), 4)
            })
            $lastTime = $now
            $lastCpu = $cpu
        }
    }
    $cpu = ($child.TotalProcessorTime - $startCpu).TotalSeconds
    [pscustomobject]@{
        MaxWorkingSetMiB = [Math]::Round($maxBytes / 1MB, 3)
        MaxPrivateCommitMiB = [Math]::Round($maxPrivate / 1MB, 3)
        SingleCoreCpuPercent = [Math]::Round(100 * $cpu / $clock.Elapsed.TotalSeconds, 4)
        ElapsedSeconds = [Math]::Round($clock.Elapsed.TotalSeconds, 3)
    }
}

function Wait-TraySettle([int]$Count) {
    if ($Count -le 0) { return }
    if ($IncludeSamples) { $null = Measure-IdleUsage 'AfterClose' $Count }
    else { Start-Sleep -Seconds $Count }
}

$samples = [Collections.Generic.List[object]]::new()
$state = Join-Path $LocalData 'LiteToken\sync-state.json'
$previous = [IO.File]::GetLastWriteTimeUtc($state)
$start = [Diagnostics.ProcessStartInfo]::new($Exe)
$start.UseShellExecute = $false
$start.WindowStyle = 'Hidden'
$start.Environment['LOCALAPPDATA'] = $LocalData
if ($TestScale) { $start.Environment['SLINT_SCALE_FACTOR'] = $TestScale }
$mutex = $null
if ([Threading.Mutex]::TryOpenExisting('Local\LiteToken.Desktop.v1', [ref]$mutex)) {
    $mutex.Dispose()
    throw 'An existing LiteToken instance owns the desktop mutex.'
}
if ([Diagnostics.Process]::GetProcessesByName('LiteToken').Count) { throw 'LiteToken is already running.' }

$timer = [Diagnostics.Stopwatch]::StartNew()
$child = [Diagnostics.Process]::Start($start)
try {
    Wait-ProbeState 'main window' { [LiteTokenProbe]::Find($child, 'Main') -ne 0 }
    $main = [LiteTokenProbe]::Find($child, 'Main')
    [LiteTokenProbe]::MoveOffscreen($child, $main)
    Wait-ProbeState 'fresh sync-state.json' {
        [IO.File]::Exists($state) -and [IO.File]::GetLastWriteTimeUtc($state) -gt $previous
    } $SyncTimeoutSeconds
    $syncSeconds = $timer.Elapsed.TotalSeconds
    $child.Refresh()
    $importPeak = $child.PeakWorkingSet64
    $sync = (Get-Content -LiteralPath $state -Raw | ConvertFrom-Json -AsHashtable).source_sync
    if ($sync.Count -ne 5 -or ($sync.Values | Where-Object { $_.io_errors -ne 0 -or $_.skipped -ne 0 })) {
        throw 'Incomplete synchronization, skipped records or fixture I/O errors.'
    }
    Start-Sleep -Seconds ([Math]::Min(5, $SettleSeconds))
    [LiteTokenProbe]::MoveOffscreen($child, $main)
    $dpi = [LiteTokenProbe]::GetDpiForWindow($main)
    $overview = Measure-IdleUsage 'Main'

    $desktop = $null
    if ($ExerciseDesktop) {
        Add-Type -AssemblyName System.Windows.Forms
        $seen = [Collections.Generic.HashSet[long]]::new()
        $screens = foreach ($screen in [Windows.Forms.Screen]::AllScreens) {
            $work = $screen.WorkingArea
            $monitor = [LiteTokenProbe]::Place($child, $main, ($work.Left + 4), ($work.Top + 4))
            if (!$monitor -or !$seen.Add($monitor)) { throw 'Did not reach a distinct monitor.' }
            Start-Sleep -Milliseconds 250
            [pscustomobject]@{
                Dpi = [LiteTokenProbe]::GetDpiForWindow($main)
                MainWindow = [LiteTokenProbe]::Size($child, $main)
            }
        }
        [LiteTokenProbe]::MoveOffscreen($child, $main)
        [LiteTokenProbe]::NotifyTaskbarCreated($child)
        Wait-ProbeState 'tray icon after TaskbarCreated' { [LiteTokenProbe]::HasTrayIcon($child) }
        $desktop = [pscustomobject]@{ Monitors = @($screens); TaskbarMessage = $true }
    }

    # src/ui/win32.rs: WM_TRAY + WM_CONTEXTMENU, WM_CLOSE_QUICK, WM_CLOSE_OVERVIEW.
    $popup = [Diagnostics.Stopwatch]::StartNew()
    [LiteTokenProbe]::Post($child, 0x8001, 0, 0x007B)
    Wait-ProbeState 'tray popup' { [LiteTokenProbe]::Find($child, 'Quick') -ne 0 } -PollMs 5
    $popup.Stop()
    $quick = [LiteTokenProbe]::Find($child, 'Quick')
    [LiteTokenProbe]::MoveOffscreen($child, $quick)
    Start-Sleep -Milliseconds 500
    [LiteTokenProbe]::Post($child, 0x8005, $quick, 0)
    Wait-ProbeState 'popup close' { [LiteTokenProbe]::Find($child, 'Quick') -eq 0 }
    [LiteTokenProbe]::Post($child, 0x8004, 0, 0)
    Wait-ProbeState 'overview close' { [LiteTokenProbe]::Find($child, 'Main') -eq 0 }
    # Show both sides of the idle transition. Trimming resident pages does
    # not imply the same reduction in private committed memory.
    $firstDelay = [Math]::Min(2, $SettleSeconds)
    Wait-TraySettle $firstDelay
    $child.Refresh()
    $afterClose = [Math]::Round($child.WorkingSet64 / 1MB, 3)
    $afterClosePrivate = [Math]::Round($child.PrivateMemorySize64 / 1MB, 3)
    Wait-TraySettle ($SettleSeconds - $firstDelay)
    $tray = Measure-IdleUsage 'Tray'

    # Measure visibility, not completion of the asynchronous report query.
    $resume = [Diagnostics.Stopwatch]::StartNew()
    [LiteTokenProbe]::Post($child, 0x8002, 0, 0)
    do {
        $window = [LiteTokenProbe]::Find($child, 'Main')
        if ($window -ne 0) { break }
        if ($child.HasExited -or $resume.Elapsed.TotalSeconds -gt 15) { throw 'Main window did not reopen.' }
        Start-Sleep -Milliseconds 5
    } while ($true)
    $resumeMs = $resume.Elapsed.TotalMilliseconds
    [LiteTokenProbe]::MoveOffscreen($child, $window)
    Start-Sleep -Seconds 2
    $child.Refresh()
    $result = [pscustomobject]@{
        WindowsVersion = [Environment]::OSVersion.Version.ToString()
        TestScale = $TestScale
        Desktop = $desktop
        Dpi = $dpi
        SamplesPerPhase = $Seconds
        TraySettleSeconds = $SettleSeconds
        StartupThroughSyncSeconds = [Math]::Round($syncSeconds, 3)
        ImportPeakMiB = [Math]::Round($importPeak / 1MB, 3)
        ProcessPeakMiB = [Math]::Round($child.PeakWorkingSet64 / 1MB, 3)
        Main = $overview
        PopupVisibleMs = [Math]::Round($popup.Elapsed.TotalMilliseconds, 2)
        AfterCloseWorkingSetMiB = $afterClose
        AfterClosePrivateCommitMiB = $afterClosePrivate
        Tray = $tray
        ReopenVisibleMs = [Math]::Round($resumeMs, 2)
        ReopenedWorkingSetMiB = [Math]::Round($child.WorkingSet64 / 1MB, 3)
    }
    if ($IncludeSamples) { $result | Add-Member -NotePropertyName Samples -NotePropertyValue $samples.ToArray() }
} finally {
    try {
        if (!$child.HasExited) {
            [LiteTokenProbe]::Post($child, 0x0010, 0, 0) # WM_CLOSE
            if (!$child.WaitForExit(15000)) { throw "Exit timed out for PID $($child.Id)." }
        }
    } finally {
        $child.Dispose()
    }
}
$result
