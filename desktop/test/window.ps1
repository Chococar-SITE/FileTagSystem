# Opens the program on a real Windows desktop, uses it with mouse and keyboard,
# takes pictures of the screen, reads the memory, closes it. Fails if anything
# of that does not work. The pictures are also printed, small, into the log.
param([Parameter(Mandatory)] $Program, [Parameter(Mandatory)] $Pictures)
$ErrorActionPreference = 'Stop'
chcp.com 65001 | Out-Null
[Console]::OutputEncoding = [Text.Encoding]::UTF8
Add-Type -AssemblyName System.Drawing, System.Windows.Forms
Add-Type @'
using System; using System.Runtime.InteropServices; using System.Text;
public static class Win {
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
  [StructLayout(LayoutKind.Sequential)] public struct KEY { public ushort vk, scan; public uint flags, time; public IntPtr extra; }
  [StructLayout(LayoutKind.Explicit, Size = 40)] public struct INPUT { [FieldOffset(0)] public uint type; [FieldOffset(8)] public KEY key; }
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, int x, int y, int d, UIntPtr e);
  [DllImport("user32.dll", SetLastError = true)] public static extern uint SendInput(uint n, INPUT[] i, int size);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, IntPtr p);
  [DllImport("user32.dll")] static extern IntPtr GetKeyboardLayout(uint thread);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr LoadKeyboardLayoutW(string id, uint f);
  [DllImport("user32.dll")] static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
  public static long Layout(IntPtr h) { return GetKeyboardLayout(GetWindowThreadProcessId(h, IntPtr.Zero)).ToInt64(); }
  public static void Ask(IntPtr h, string id) { PostMessageW(h, 0x50, IntPtr.Zero, LoadKeyboardLayoutW(id, 1)); }
  public static uint Type(string s) {
    var all = new INPUT[s.Length * 2];
    for (int i = 0; i < s.Length; i++) for (int up = 0; up < 2; up++) {
      all[i * 2 + up].type = 1; all[i * 2 + up].key.scan = s[i]; all[i * 2 + up].key.flags = (uint)(4 | up * 2);
    }
    return SendInput((uint)all.Length, all, Marshal.SizeOf(typeof(INPUT)));
  }
}
'@
[void][Win]::SetProcessDPIAware()
$Pictures = (New-Item -ItemType Directory -Force $Pictures).FullName
$script:failed = @()
function Check($ok, $what) {
  if ($ok) { "ok      $what" } else { "FAILED  $what"; $script:failed += $what }
}

"--- the machine"
Get-CimInstance Win32_VideoController | ForEach-Object { "display adapter: $($_.Name), driver $($_.DriverVersion)" }
"session: $((Get-Process -Id $PID).SessionId), interactive: $([Environment]::UserInteractive)"
"screen: $([Windows.Forms.Screen]::PrimaryScreen.Bounds)"
$fonts = (New-Object Drawing.Text.InstalledFontCollection).Families.Name
"fonts for Chinese: $(($fonts -match 'JhengHei|MingLiU|YaHei|SimSun') -join ', ')"

# ── folders with Chinese names ───────────────────────────────────────────────
$base = Join-Path $env:RUNNER_TEMP 'trial'
$library = Join-Path $base '我的檔案'
$photos = Join-Path $library '照片'
foreach ($d in '文件', '照片', '照片\2024 京都旅行', '照片\家人', '音樂') { [void](New-Item -ItemType Directory -Force (Join-Path $library $d)) }
foreach ($n in '會議記錄（十二月）.txt', '購物清單.txt', 'かな と 漢字.txt', '鬱龜鑿臺灣，標點「引號」！.txt', 'Report final.docx') {
  Set-Content (Join-Path $library $n) ('內容' * 200)
}
$font = New-Object Drawing.Font('Arial', 90)
foreach ($i in 1..200) {
  $k = if ($i % 10) { 1 } else { 2.5 } # some as large as from a camera
  $bmp = New-Object Drawing.Bitmap([int](1600 * $k), [int](1200 * $k))
  $g = [Drawing.Graphics]::FromImage($bmp); $g.ScaleTransform($k, $k)
  $a = [Drawing.Color]::FromArgb(($i * 47) % 256, ($i * 91) % 256, ($i * 29) % 256)
  $b = [Drawing.Color]::FromArgb(($i * 13 + 120) % 256, ($i * 57 + 60) % 256, ($i * 83 + 30) % 256)
  $all = New-Object Drawing.Rectangle(0, 0, 1600, 1200)
  $g.FillRectangle((New-Object Drawing.Drawing2D.LinearGradientBrush($all, $a, $b, 45)), $all)
  $g.DrawString("$i", $font, [Drawing.Brushes]::White, 640, 520)
  $bmp.Save((Join-Path $photos ('相片 {0:000}.jpg' -f $i)), [Drawing.Imaging.ImageFormat]::Jpeg)
  $g.Dispose(); $bmp.Dispose()
}
function Contents { Get-ChildItem $library -Recurse -File | Sort-Object FullName | ForEach-Object { "$($_.FullName) $($_.LastWriteTimeUtc.Ticks) $((Get-FileHash $_.FullName).Hash)" } }
$before = Contents

# ── the program, as somebody would unpack it ─────────────────────────────────
$home2 = Join-Path $base '檔案標籤試用'
[void](New-Item -ItemType Directory -Force (Join-Path $home2 'data'))
$exe = Join-Path $home2 'FileTag.exe'
Copy-Item $Program $exe
$log = Join-Path $home2 'FileTag-log.txt'
# Neither may be looked at: both name a database that is not there.
$env:DATABASE_URL = 'postgres://a:b@127.0.0.1:1/c'
$env:DATA_DIR = Join-Path $base 'elsewhere'
Set-Content (Join-Path $home2 'data\database.json') '{ "host": "127.0.0.1" }'

function Start-It($arguments) {
  $o = @{ FilePath = $exe; PassThru = $true; WorkingDirectory = $env:SystemRoot }
  if ($arguments) { $o.ArgumentList = $arguments }
  $p = Start-Process @o
  [void]$p.Handle # else the exit code is lost
  $p
}
function Wait-Log($what, $seconds) {
  $end = (Get-Date).AddSeconds($seconds)
  while ((Get-Date) -lt $end) {
    if ((Test-Path $log) -and (Select-String -Quiet -SimpleMatch $what $log -Encoding utf8)) { return $true }
    Start-Sleep -Milliseconds 200
  }
  $false
}
$script:n = 0
function Shot($name, $small = 1000) {
  $script:n++
  $s = [Windows.Forms.Screen]::PrimaryScreen.Bounds
  $bmp = New-Object Drawing.Bitmap($s.Width, $s.Height)
  $g = [Drawing.Graphics]::FromImage($bmp); $g.CopyFromScreen(0, 0, 0, 0, $s.Size); $g.Dispose()
  $file = '{0:00}-{1}' -f $script:n, $name
  $bmp.Save("$Pictures\$file.png")
  # For the log: only the window, not wider than $small.
  $cut = $bmp
  if ($script:p -and -not $script:p.HasExited -and $script:p.MainWindowHandle -ne 0) {
    $r = New-Object Win+RECT; [void][Win]::GetWindowRect($script:p.MainWindowHandle, [ref]$r)
    $area = [Drawing.Rectangle]::Intersect((New-Object Drawing.Rectangle($r.L, $r.T, ($r.R - $r.L), ($r.B - $r.T))), $s)
    if ($area.Width -gt 50 -and $area.Height -gt 50) { $cut = $bmp.Clone($area, $bmp.PixelFormat) }
  }
  $k = [Math]::Min(1, $small / $cut.Width)
  $out = New-Object Drawing.Bitmap([int]($cut.Width * $k), [int]($cut.Height * $k))
  $g = [Drawing.Graphics]::FromImage($out); $g.InterpolationMode = 'HighQualityBicubic'
  $g.DrawImage($cut, 0, 0, $out.Width, $out.Height); $g.Dispose()
  $colours = New-Object 'Collections.Generic.HashSet[int]'
  for ($x = 0; $x -lt $out.Width; $x += 3) { for ($y = 40; $y -lt $out.Height; $y += 3) { [void]$colours.Add($out.GetPixel($x, $y).ToArgb()) } }
  $script:colours = $colours.Count
  $mem = New-Object IO.MemoryStream
  $jpeg = [Drawing.Imaging.ImageCodecInfo]::GetImageEncoders() | Where-Object MimeType -eq 'image/jpeg'
  $q = New-Object Drawing.Imaging.EncoderParameters(1)
  $q.Param[0] = New-Object Drawing.Imaging.EncoderParameter([Drawing.Imaging.Encoder]::Quality, [long]82)
  $out.Save($mem, $jpeg, $q)
  "::group::picture $file ($($script:colours) colours)"
  "PICTURE $file"
  $text = [Convert]::ToBase64String($mem.ToArray())
  for ($i = 0; $i -lt $text.Length; $i += 4000) { 'B64 ' + $text.Substring($i, [Math]::Min(4000, $text.Length - $i)) }
  "END $file"
  "::endgroup::"
}
function Front { [void][Win]::SetForegroundWindow($script:p.MainWindowHandle); Start-Sleep -Milliseconds 300 }
# At a place in the window's own measure, whatever the scale.
function Click($x, $y) {
  $h = $script:p.MainWindowHandle
  $k = [Win]::GetDpiForWindow($h) / 96
  $at = New-Object Win+POINT; $at.X = [int]($x * $k); $at.Y = [int]($y * $k)
  [void][Win]::ClientToScreen($h, [ref]$at)
  [void][Win]::SetCursorPos($at.X, $at.Y); Start-Sleep -Milliseconds 150
  [Win]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 60
  [Win]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 700
}
function Memory($when) {
  $script:p.Refresh()
  'NUMBER {0}: working set {1:N1} MB, private {2:N1} MB, peak {3:N1} MB, threads {4}, handles {5}' -f $when,
    ($script:p.WorkingSet64 / 1MB), ($script:p.PrivateMemorySize64 / 1MB), ($script:p.PeakWorkingSet64 / 1MB), $script:p.Threads.Count, $script:p.HandleCount
}
function Key([uint16] $vk, [uint16] $scan) {
  $i = New-Object 'Win+INPUT[]' 2
  foreach ($up in 0, 1) {
    $one = New-Object Win+INPUT; $one.type = 1
    $k = New-Object Win+KEY; $k.vk = $vk; $k.scan = $scan; $k.flags = 2 * $up
    $one.key = $k; $i[$up] = $one
  }
  [void][Win]::SendInput(2, $i, [Runtime.InteropServices.Marshal]::SizeOf([type][Win+INPUT])); Start-Sleep -Milliseconds 250
}
function Close-It($what) {
  $t = Get-Date
  [void]$script:p.CloseMainWindow()
  $gone = $script:p.WaitForExit(20000)
  Check $gone "$what ends by itself when its window is closed ($([int]((Get-Date) - $t).TotalMilliseconds) ms)"
  if ($gone) { Check ($script:p.ExitCode -eq 0) "exit code $($script:p.ExitCode)" } else { $script:p.Kill() }
}

try {
  "--- first start: the page with the button"
  $script:p = Start-It
  $seen = Wait-Log '第一個畫面' 60
  Check $seen 'first frame'
  Start-Sleep 3; $script:p.Refresh()
  Check (-not $script:p.HasExited) 'the program is alive'
  Shot 'start'
  if (-not $seen -or $script:p.HasExited) { throw 'no window' }
  Memory 'start page'
  Check ($script:colours -gt 20) "the picture is not one colour ($($script:colours))"
  $h = $script:p.MainWindowHandle
  $r = New-Object Win+RECT; [void][Win]::GetClientRect($h, [ref]$r)
  "client area: $($r.R) x $($r.B), dpi $([Win]::GetDpiForWindow($h))"
  "the second program:"
  $two = Start-It
  Start-Sleep 4; $two.Refresh()
  Check (-not $two.HasExited -and $two.MainWindowTitle -match '檔案標籤') "a second start on the same data says why it does not open: '$($two.MainWindowTitle)'"
  Shot 'second-start' 800
  if (-not $two.HasExited) { $two.Kill(); [void]$two.WaitForExit(5000) }
  # The button, the system's own dialog, a folder: as a person would.
  Front
  $k = [Win]::GetDpiForWindow($h) / 96
  Click ($r.R / $k / 2) (($r.B / $k - 26) / 2 + 6)
  Start-Sleep 4; Shot 'dialog'
  [void][Win]::Type($library); Start-Sleep 1
  # Goes there first, and takes it the second time.
  Key 0x0D 0x1C; Start-Sleep 2; Key 0x0D 0x1C
  $chosen = Wait-Log '資料夾已開啟' 15
  Start-Sleep 1; Shot 'chosen'
  Check $chosen 'a folder chosen with the button and the dialog of the system'
  Get-Content $log -Encoding utf8
  Close-It 'the program'

  "--- second start: a folder"
  $script:p = Start-It @('--test-open', "`"$library`"")
  Check (Wait-Log '資料夾已開啟' 60) 'folder opened'
  Start-Sleep 3; $script:p.Refresh(); Front
  Shot 'list'
  Memory 'list'
  # The second row, after 文件.
  Click 500 (48 + 32 + 28 + 14)
  Start-Sleep 1; Shot 'list-of-folder'
  Click 426 24
  Start-Sleep 5; Shot 'thumbnails'
  $many = $script:colours
  Check ($many -gt 1000) "thumbnails are drawn ($many colours)"
  Memory 'thumbnails'
  # Wheel to the end and back.
  Click 700 85
  foreach ($d in (@(-360) * 40) + (@(360) * 40)) { [Win]::mouse_event(0x800, 0, 0, $d, [UIntPtr]::Zero); Start-Sleep -Milliseconds 250 }
  Start-Sleep 2; Shot 'scrolled'
  Memory 'thumbnails, scrolled through'
  Click 505 24
  Start-Sleep 1; Shot 'thumbnails-dark'
  Click 150 24
  $sent = [Win]::Type('相片 1')
  Start-Sleep 1; Shot "typed"
  "characters sent: $($sent / 2)"
  Click 366 24
  Start-Sleep 1; Shot 'typed-list'
  $cpu = $script:p.TotalProcessorTime.TotalSeconds; Start-Sleep 10; $script:p.Refresh()
  'NUMBER processor in 10 s without input: {0:N2} s' -f ($script:p.TotalProcessorTime.TotalSeconds - $cpu)
  Memory 'idle 10 s'
  $net = @(Get-NetTCPConnection -OwningProcess $script:p.Id -ErrorAction SilentlyContinue) + @(Get-NetUDPEndpoint -OwningProcess $script:p.Id -ErrorAction SilentlyContinue)
  Check ($net.Count -eq 0) "no network connection and no port ($($net.Count))"
  Check (-not $script:p.HasExited) 'the program is still alive'
  if (Test-Path "$PSScriptRoot\ime.ps1") { . "$PSScriptRoot\ime.ps1" }
  Close-It 'the program'

  "--- afterwards"
  $text = Get-Content $log -Raw -Encoding utf8
  $text
  Check ($text -match '資料庫已關閉' -and $text -match '程式正常結束') 'database closed, normal end'
  Check ($text -notmatch '我的檔案|相片') "no names in the log"
  $wal = Join-Path $home2 'data\filetag.db-wal'
  Check (-not (Test-Path $wal) -or (Get-Item $wal).Length -eq 0) 'the database is one file'
  Check (-not (Test-Path $env:DATA_DIR)) 'nothing from the environment'
  Check ($null -eq (Compare-Object $before (Contents))) 'the files are unchanged'
  "data: $((Get-ChildItem (Join-Path $home2 'data')).Name -join ', ')"
}
finally {
  if ((Test-Path $log) -and $script:failed) { "--- log"; Get-Content $log -Encoding utf8 }
  if ($script:p -and -not $script:p.HasExited) { $script:p.Kill() }
}
if ($script:failed) { throw "failed: $($script:failed -join '; ')" }
'everything worked'
