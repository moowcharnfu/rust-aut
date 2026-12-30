# 分辨率变化录制/回放兼容性验证（Windows 作业脚本）。
# 由 .github/workflows/resolution-matrix.yml 调用，windows-latest runner。
# 必备用例失败时以非零码退出；每条结果写入 GITHUB_STEP_SUMMARY 表格。

$ErrorActionPreference = "Continue"
$cli = "$PWD\target\release\rust-aut-cli.exe"
$out = "$PWD\artifacts"
New-Item -ItemType Directory -Force $out | Out-Null
$table = "$out\table.md"
Set-Content -Path $table -Value ""
$flag = "$out\flag"
Remove-Item $flag -ErrorAction SilentlyContinue

function Add-Row($name, $result) {
  Write-Host "用例: $name => $result"
  Add-Content -Path $table -Value "| $name | $result |"
}
function Fail-Flag { Add-Content -Path $flag -Value "fail" }

# ---- 高危项证据：CLI 是否内嵌 PerMonitorV2 manifest（UTF-8 与 UTF-16LE 都查） ----
$bin = [IO.File]::ReadAllBytes($cli)
$ascii = [Text.Encoding]::ASCII.GetString($bin)
$unicode = [Text.Encoding]::Unicode.GetString($bin)
$found = ($ascii + $unicode).Contains("dpiAwareness") -and ($ascii + $unicode).Contains("PerMonitorV2")
if ($found) {
  Add-Row "rust-aut-cli.exe 内嵌 PerMonitorV2 manifest" "✅"
} else {
  Add-Row "rust-aut-cli.exe 内嵌 PerMonitorV2 manifest" "❌ 未找到（高 DPI 风险坐实）"
  Fail-Flag
}

# ---- Win32 P/Invoke：窗口枚举（诊断 + FindWindow 兜底查找） ----
Add-Type -TypeDefinition @'
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class WinEnum {
  public delegate bool EnumProc(IntPtr hWnd, IntPtr lParam);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr lParam);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
  public static IntPtr FindByTitle(string title) {
    IntPtr found = IntPtr.Zero;
    EnumWindows((h, l) => {
      if (IsWindowVisible(h)) {
        var sb = new StringBuilder(256);
        GetWindowText(h, sb, 256);
        if (sb.ToString() == title) { found = h; return false; }
      }
      return true;
    }, IntPtr.Zero);
    return found;
  }
  public static void Dump() {
    EnumWindows((h, l) => {
      if (IsWindowVisible(h)) {
        var sb = new StringBuilder(256);
        GetWindowText(h, sb, 256);
        if (sb.Length > 0) Console.WriteLine("  窗口: " + sb);
      }
      return true;
    }, IntPtr.Zero);
  }
}
'@

# ---- Win32 P/Invoke：光标点击 + 分辨率切换 ----
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class Native {
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint x, uint y, uint d, UIntPtr e);
  public static void Click(int x, int y) {
    SetCursorPos(x, y); System.Threading.Thread.Sleep(150);
    mouse_event(2, 0, 0, 0, UIntPtr.Zero); System.Threading.Thread.Sleep(70);
    mouse_event(4, 0, 0, 0, UIntPtr.Zero);
  }
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
  public static void KeyPress(byte vk) {
    keybd_event(vk, 0, 0, UIntPtr.Zero); System.Threading.Thread.Sleep(40);
    keybd_event(vk, 0, 2, UIntPtr.Zero);
  }
  public static void ShiftA() {
    keybd_event(0x10, 0, 0, UIntPtr.Zero); System.Threading.Thread.Sleep(60);
    KeyPress(0x41);
    System.Threading.Thread.Sleep(40);
    keybd_event(0x10, 0, 2, UIntPtr.Zero);
  }
  public static void CtrlC() {
    keybd_event(0x11, 0, 0, UIntPtr.Zero); System.Threading.Thread.Sleep(60);
    KeyPress(0x43);
    System.Threading.Thread.Sleep(40);
    keybd_event(0x11, 0, 2, UIntPtr.Zero);
  }
  public static void WheelAt(int x, int y, int delta) {
    SetCursorPos(x, y); System.Threading.Thread.Sleep(100);
    mouse_event(0x0800, 0, 0, (uint)delta, UIntPtr.Zero);
  }
  [DllImport("user32.dll", CharSet = CharSet.Unicode)]
  public static extern IntPtr FindWindow(string cls, string title);
  [StructLayout(LayoutKind.Sequential)]
  public struct RECT { public int L, T, R, B; }
  [DllImport("user32.dll")]
  public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)]
  public static extern bool EnumDisplaySettings(string dev, int mode, ref DEVMODE dm);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)]
  public static extern int ChangeDisplaySettings(ref DEVMODE dm, int flags);
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  public struct DEVMODE {
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string dmDeviceName;
    public short dmSpecVersion, dmDriverVersion, dmSize, dmDriverExtra;
    public int dmFields;
    public int dmPositionX, dmPositionY, dmDisplayOrientation, dmDisplayFixedOutput;
    public short dmColor, dmDuplex, dmYResolution, dmDitherType;
    public int dmPelsWidth, dmPelsHeight, dmDisplayFlags, dmDisplayFrequency;
  }
  public static int SetRes(int w, int h) {
    DEVMODE dm = new DEVMODE();
    dm.dmSize = (short)Marshal.SizeOf(typeof(DEVMODE));
    if (!EnumDisplaySettings(null, -1, ref dm)) return -1;
    dm.dmPelsWidth = w; dm.dmPelsHeight = h;
    dm.dmFields = 0x80000 | 0x100000;
    return ChangeDisplaySettings(ref dm, 0);
  }
}
'@

# ---- 目标应用：WinForms 窗口，按钮 + 文本框，位置尺寸可参数化 ----
Add-Type -ReferencedAssemblies @('System.Windows.Forms','System.Drawing') -TypeDefinition @'
using System; using System.Windows.Forms;
public class TargetApp {
  [STAThread]
  static void Main(string[] a) {
    int L = a.Length > 0 ? int.Parse(a[0]) : 100;
    int T = a.Length > 1 ? int.Parse(a[1]) : 100;
    int W = a.Length > 2 ? int.Parse(a[2]) : 460;
    int H = a.Length > 3 ? int.Parse(a[3]) : 340;
    var f = new Form { Text = "AutoTarget", Left = L, Top = T, Width = W, Height = H,
                       StartPosition = FormStartPosition.Manual };
    var b = new Button { Text = "OK", Left = 40, Top = 230, Width = 110, Height = 42 };
    var t = new TextBox { Left = 40, Top = 30, Width = 300 };
    // 注意：不得在点击后修改窗口标题。录制会把点击时刻的窗口标题写入 target.windowTitle，
    // 若交互导致标题变化，对"新进程"回放时 window_title 硬过滤必然失配（2026-12-19 CI 复现）
    b.Click += (s, e) => { };
    f.Controls.Add(b); f.Controls.Add(t);
    f.Show(); Application.DoEvents();
    Console.Error.WriteLine("AutoTarget ready");
    Application.Run(f);
  }
}
'@ -OutputAssembly "$PWD\AutoTarget.exe" -OutputType WindowsApplication

function Start-Target([int]$l, [int]$t, [int]$w, [int]$h) {
  Start-Process "$PWD\AutoTarget.exe" -ArgumentList "$l", "$t", "$w", "$h"
  # GUI 冷启动 + Defender 扫描新 exe 实测超过 30 秒，轮询最长 90 秒
  $hwnd = [IntPtr]::Zero
  for ($i = 0; $i -lt 180; $i++) {
    Start-Sleep -Milliseconds 500
    $hwnd = [Native]::FindWindow($null, "AutoTarget")
    if ($hwnd -ne [IntPtr]::Zero) { break }
  }
  if ($hwnd -eq [IntPtr]::Zero) {
    # 兜底：FindWindow 等不到时用 EnumWindows 按标题精确匹配再试一轮
    for ($i = 0; $i -lt 30; $i++) {
      Start-Sleep -Milliseconds 500
      $hwnd = [WinEnum]::FindByTitle("AutoTarget")
      if ($hwnd -ne [IntPtr]::Zero) { break }
    }
  }
  if ($hwnd -eq [IntPtr]::Zero) {
    # 诊断信息：进程是否还活着 + 当前所有可见顶层窗口标题
    $alive = Get-Process AutoTarget -ErrorAction SilentlyContinue
    Write-Host "诊断: AutoTarget 进程存在=$([bool]$alive)"
    Write-Host "诊断: 当前可见顶层窗口:"
    [WinEnum]::Dump()
  }
  if ($hwnd -eq [IntPtr]::Zero) { return $null }
  # CI 桌面上托管 agent 的 WindowsTerminal 可能覆盖目标窗口，强制把目标带到前台，
  # 否则录制会命中覆盖层并记下错误的 launch 目标
  Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class Foreground {
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int w, int h2, uint flags);
}
'@ -ErrorAction SilentlyContinue
  # 保持 TOPMOST（不取消）：SetForegroundWindow 受前台锁限制可能失败，
  # 只有 TOPMOST 能保证目标永远盖过全屏的 WindowsTerminal
  $topmost = [Foreground]::SetWindowPos($hwnd, [IntPtr](-1), 0, 0, 0, 0, 0x0001 -bor 0x0002 -bor 0x0040)
  Write-Host "诊断: SetWindowPos TOPMOST 结果=$topmost"
  [void][Foreground]::SetForegroundWindow($hwnd)
  Start-Sleep -Milliseconds 500
  $r = New-Object "Native+RECT"
  [void][Native]::GetWindowRect($hwnd, [ref]$r)
  Write-Host "诊断: AutoTarget 窗口 rect = L=$($r.L) T=$($r.T) R=$($r.R) B=$($r.B)（期望 ${l},${t},${w}x${h}）"
  # 标题栏按约 30px 估算，返回窗口内按钮 / 文本框的屏幕坐标
  @{ Hwnd = $hwnd; Rect = $r;
     BtnX = $r.L + 95; BtnY = $r.T + 30 + 251;
     TxtX = $r.L + 150; TxtY = $r.T + 30 + 40 }
}

# ---- 基准录制（1000x800 目标窗口） ----
$win = Start-Target 100 100 460 340
if (-not $win) { Add-Row "启动 AutoTarget" "❌ 未找到窗口"; Fail-Flag; throw "target window missing" }

# 注意：不能用 Start-Process -PassThru 的 $rec.ExitCode——即使补调无参 WaitForExit()，
# Windows PowerShell 5.1 下该属性仍可能为 $null（2026-12-19 CI 实测 "FAIL exit=" 空值误报）。
# 改用 Start-Job 同步执行并经 Receive-Job 取 $LASTEXITCODE，绕开该 quirk
$recordJob = Start-Job -ScriptBlock {
  param($cliPath, $outDir)
  [Console]::OutputEncoding = [Text.Encoding]::UTF8
  & $cliPath record -o "$outDir\win-base.json" --name ci --max-seconds 10 `
    >"$outDir\record.out.log" 2>"$outDir\record.err.log"
  $LASTEXITCODE
} -ArgumentList $cli, $out
# Start-Job 异步运行：等待启动窗口期后注入两下点击，再阻塞等录制退出
Start-Sleep -Seconds 3
[Native]::Click($win.BtnX, $win.BtnY)
Start-Sleep -Seconds 1
[Native]::Click($win.TxtX, $win.TxtY)
if (Wait-Job $recordJob -Timeout 60) {
  $recRc = Receive-Job $recordJob
  if ($recRc -eq 0) {
    Add-Row "record 基准录制" "✅ PASS"
  } else {
    Add-Row "record 基准录制" "❌ FAIL exit=$recRc"; Fail-Flag
    Write-Host "--- record stderr 尾部 ---"
    Get-Content "$out\record.err.log" -Tail 20 -Encoding UTF8 -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "  $_" }
  }
} else {
  Stop-Job $recordJob
  Add-Row "record 基准录制" "❌ 超时未退出"; Fail-Flag
}
Remove-Job $recordJob -Force

if (Test-Path "$out\win-base.json") {
  $j = Get-Content "$out\win-base.json" -Raw | ConvertFrom-Json
  # 录制目标必须是 AutoTarget；命中别的窗口（如覆盖层的 WindowsTerminal）说明置顶失败
  $launchApp = ($j.steps | Where-Object { $_.action.type -eq "launch" } | Select-Object -First 1).action.app.name
  Write-Host "诊断: 录制的 launch 目标 = $launchApp"
  if ($launchApp -ne "AutoTarget") {
    Add-Row "录制目标校验" "❌ 目标是 $launchApp 而非 AutoTarget（窗口被覆盖，置顶失败）"; Fail-Flag
  } else {
    Add-Row "录制目标校验" "✅ AutoTarget"
  }
  $clicks = @($j.steps | Where-Object { $_.action.type -eq "click" })
  if ($clicks.Count -gt 0 -and $clicks[0].action.target.windowFrame) {
    Add-Row "windowFrame 已记录" "✅"
  } else {
    Add-Row "windowFrame 已记录" "❌ 缺失（比例映射无法生效）"; Fail-Flag
  }
  # 诊断：录制写入 target 的窗口标题与坐标，用于核对 window_title 硬过滤失配假设
  $firstTarget = ($clicks | Select-Object -First 1).action.target
  Write-Host "诊断: 首个 click target windowTitle=$($firstTarget.windowTitle) point=$($firstTarget.point -join ',')"
  # 诊断：录制 target 完整字段（role/title/identifier/windowFrame/path），定位 AX 主路径失配的具体条件
  Write-Host "诊断: 录制 target 全文 = $($firstTarget | ConvertTo-Json -Depth 8 -Compress)"
} else {
  Add-Row "win-base.json 已生成" "❌ 不存在（录制失败，跳过所有回放用例）"; Fail-Flag
  exit 1
}

function Run-Replay($mode, $extra) {
  & $cli replay "$out\win-base.json" @extra >"$out\replay-$mode.log" 2>&1
  if ($LASTEXITCODE -eq 0) { Add-Row "replay-$mode" "✅ PASS" }
  else {
    Add-Row "replay-$mode" "❌ FAIL exit=$LASTEXITCODE"; Fail-Flag
    Write-Host "--- replay-$mode 失败日志尾部 ---"
    Get-Content "$out\replay-$mode.log" -Tail 20 | ForEach-Object { Write-Host "  $_" }
  }
}

# ---- 对照组：原分辨率原窗口回放 ----
Run-Replay "dryrun-base" @("--dry-run")
Run-Replay "real-base" @()

# ---- 实验组：切换分辨率 + 缩小窗口 ----
$rc = [Native]::SetRes(800, 600)
if ($rc -eq 0) { Add-Row "分辨率切换 800x600" "✅ ChangeDisplaySettings 成功" }
else { Add-Row "分辨率切换 800x600" "⚠️ rc=$rc，退化为窗口缩放路径" }

Get-Process AutoTarget -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Seconds 1
# 注意：按钮位于客户区 (40, 230..272)，窗口客户区高 = H-39(标题栏)，
# 300x260 时按钮被截出可视区导致 UIA 定位失败；400x320 保证按钮完整可见
$win = Start-Target 40 40 400 320
if (-not $win) { Add-Row "重启 AutoTarget（小窗口）" "❌ 未找到窗口"; Fail-Flag; throw "target window missing after resize" }
# WinForms 窗口刚显示时 UIA 树可能尚未构建完成，等 2 秒再回放
Start-Sleep -Seconds 2

# 诊断（独立观测，不依赖 rust-aut）：用 UIA 直接 dump 小窗口的控件树，
# 对照录制 path 判断 AX 主路径失配发生在哪一层（树缺 / 标题失配 / path 对齐失败）
# 注意：不用 C# Add-Type（PS 5.1 下编译 UIAutomation 引用会失败，2026-12-19 CI 实测），
# 直接加载 GAC 程序集后用 PowerShell 递归函数实现
try {
  Add-Type -AssemblyName UIAutomationClient
  Add-Type -AssemblyName UIAutomationTypes
  $uiaRoot = [System.Windows.Automation.AutomationElement]::FromHandle($win.Hwnd)
  if ($null -eq $uiaRoot) {
    Write-Host "诊断: UIA FromHandle 返回 null"
  } else {
    $rc0 = $uiaRoot.Current
    Write-Host "诊断: UIA 根 = $($rc0.ControlType.ProgrammaticName) name=[$($rc0.Name)] rect=$($rc0.BoundingRectangle)"
    function Dump-Uia([System.Windows.Automation.AutomationElement]$node, [int]$depth) {
      if ($depth -gt 6) { return }
      $walker = [System.Windows.Automation.TreeWalker]::ControlViewWalker
      $child = $walker.GetFirstChild($node)
      while ($null -ne $child) {
        try {
          $c = $child.Current
          Write-Host ("诊断: UIA " + ("  " * $depth) + "$($c.ControlType.ProgrammaticName) name=[$($c.Name)] automationId=[$($c.AutomationId)] rect=$($c.BoundingRectangle) enabled=$($c.IsEnabled)")
          Dump-Uia $child ($depth + 1)
        } catch {
          Write-Host "诊断: UIA $("  " * $depth)<节点读取失败: $_>"
        }
        $child = $walker.GetNextSibling($child)
      }
    }
    Dump-Uia $uiaRoot 0
  }
} catch {
  Write-Host "诊断: UIA dump 失败: $_"
}

Run-Replay "dryrun-resized" @("--dry-run")
Run-Replay "real-resized" @()
Run-Replay "fallback-resized" @("--allow-coordinate-fallback")

# ---- 键盘（Shift 大写 / Ctrl 快捷键）与滚轮方向录制验证 ----
Get-Process AutoTarget -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Seconds 1
$win = Start-Target 100 100 460 340
if (-not $win) { Add-Row "键盘/滚轮目标窗口" "❌ 未找到窗口"; Fail-Flag }
else {
  $kbJob = Start-Job -ScriptBlock {
    param($cliPath, $outDir)
    [Console]::OutputEncoding = [Text.Encoding]::UTF8
    & $cliPath record -o "$outDir\win-kb.json" --name kb --max-seconds 10 `
      >"$outDir\record-kb.out.log" 2>"$outDir\record-kb.err.log"
    $LASTEXITCODE
  } -ArgumentList $cli, $out
  Start-Sleep -Seconds 3
  [Native]::Click($win.TxtX, $win.TxtY)
  Start-Sleep -Milliseconds 300
  [Native]::ShiftA()
  Start-Sleep -Milliseconds 400
  [Native]::CtrlC()
  Start-Sleep -Milliseconds 400
  [Native]::WheelAt($win.TxtX, $win.TxtY, 120)
  Start-Sleep -Milliseconds 300
  [Native]::WheelAt($win.TxtX, $win.TxtY, -120)
  [void](Wait-Job $kbJob -Timeout 30)
  $kbRc = Receive-Job $kbJob
  Remove-Job $kbJob -Force
  if ($kbRc -ne 0 -or -not (Test-Path "$out\win-kb.json")) {
    Add-Row "键盘/滚轮录制" "❌ FAIL exit=$kbRc"; Fail-Flag
    Write-Host "--- record-kb stderr 尾部 ---"
    Get-Content "$out\record-kb.err.log" -Tail 20 -Encoding UTF8 -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "  $_" }
  } else {
    $kj = Get-Content "$out\win-kb.json" -Raw | ConvertFrom-Json
    $types = @($kj.steps | Where-Object { $_.action.type -eq "typeText" } | ForEach-Object { $_.action.text }) -join ""
    $raws = @($kj.steps | Where-Object { $_.action.type -eq "rawKey" })
    $scrolls = @($kj.steps | Where-Object { $_.action.type -eq "scroll" })
    if ($types -ceq "A") { Add-Row "Shift+A 录制为大写 A" "✅" }
    else { Add-Row "Shift+A 录制为大写 A" "❌ 实际文本=[$types]"; Fail-Flag }
    if ($raws.Count -ge 1) { Add-Row "Ctrl+C 录制为 RawKey" "✅" }
    else { Add-Row "Ctrl+C 录制为 RawKey" "❌ 未生成 RawKey"; Fail-Flag }
    $dirs = @($scrolls | ForEach-Object { $_.action.direction }) -join ","
    if ($dirs -ceq "up,down") { Add-Row "滚轮方向 up/down" "✅" }
    else { Add-Row "滚轮方向 up/down" "❌ 实际=$dirs（数量 $($scrolls.Count)）"; Fail-Flag }
    & $cli replay "$out\win-kb.json" >"$out\replay-kb.log" 2>&1
    if ($LASTEXITCODE -eq 0) { Add-Row "键盘/滚轮回放" "✅ PASS" }
    else { Add-Row "键盘/滚轮回放" "❌ FAIL exit=$LASTEXITCODE"; Fail-Flag }
  }
}

"## Windows 结果`n`n| 用例 | 结果 |`n|---|---|" | Add-Content -Path $env:GITHUB_STEP_SUMMARY
Get-Content $table | Add-Content -Path $env:GITHUB_STEP_SUMMARY
if (Test-Path $flag) { throw "Windows 矩阵存在失败用例" }
exit 0
