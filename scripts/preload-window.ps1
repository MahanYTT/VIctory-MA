# The preload's progress window: the title's splash screen with the step the preload is at, how far it is,
# live throughput, elapsed time, and smoothed ETA. play-foxhound.ps1 dot-sources this and passes it every line
# `victory preload` prints; the window runs on a thread of its own, so it stays responsive while the preload is
# quiet. Skip (or Esc) ends the preload (what it did is kept) and lets the game start; the window closes when
# the game's window opens. Nothing here is needed for a start: if the window cannot open, the preload goes on
# in the console alone.
#
#   . .\scripts\preload-window.ps1
#   $w = Start-PreloadWindow -Splash (Get-SplashImage $Exe '') -StateFile <file>
#   ... | ForEach-Object { Update-PreloadWindow $w "$_" }
#   Complete-PreloadWindow $w 'Preload done after 4.2 min.' $true

# The picture behind the window: -Splash when given (a file, or an http(s) URL fetched once into
# splash under VICTORY_HOME, default %LOCALAPPDATA%\victory), else the title's own splash screen
# (SplashScreenImage in MicrosoftGame.config beside the executable). '' when there is none: the window is then plain.
function Get-SplashImage([string]$Exe, [string]$Splash, [string]$HomeDir = '') {
    if ($Splash -match '^https?://') {
        if (-not $HomeDir) {
            $HomeDir = if ($env:VICTORY_HOME) { $env:VICTORY_HOME } else { Join-Path $env:LOCALAPPDATA 'victory' }
        }
        $dir = Join-Path $HomeDir 'splash'
        $name = [IO.Path]::GetFileName(([Uri]$Splash).AbsolutePath)
        if (-not $name) { $name = 'splash.jpg' }
        $file = Join-Path $dir $name
        if (-not (Test-Path -LiteralPath $file)) {
            try {
                New-Item -ItemType Directory -Force $dir | Out-Null
                $ProgressPreference = 'SilentlyContinue'
                Invoke-WebRequest -UseBasicParsing -Uri $Splash -OutFile "$file.part" -TimeoutSec 30
                Move-Item -LiteralPath "$file.part" $file -Force
            } catch {
                Remove-Item -LiteralPath "$file.part" -ErrorAction SilentlyContinue
                Write-Host "Could not get $Splash ($($_.Exception.Message)): the title's own splash instead."
            }
        }
        if (Test-Path -LiteralPath $file) { return $file }
    } elseif ($Splash) {
        if (Test-Path -LiteralPath $Splash) { return (Resolve-Path -LiteralPath $Splash).Path }
        Write-Host "No $Splash`: the title's own splash instead."
    }
    $dir = [IO.Path]::GetDirectoryName($Exe)
    $name = 'xbs_splash.png'
    $config = Join-Path $dir 'MicrosoftGame.config'
    if ((Test-Path -LiteralPath $config) -and (Get-Content -LiteralPath $config -Raw) -match 'SplashScreenImage="([^"]+)"') {
        $name = $Matches[1]
    }
    $file = Join-Path $dir $name
    if (Test-Path -LiteralPath $file) { return $file }
    return ''
}

# The title's square logo (Square150x150Logo in MicrosoftGame.config) for the window's taskbar icon, or ''.
function Get-SplashIcon([string]$Exe) {
    $dir = [IO.Path]::GetDirectoryName($Exe)
    $config = Join-Path $dir 'MicrosoftGame.config'
    if ((Test-Path -LiteralPath $config) -and (Get-Content -LiteralPath $config -Raw) -match 'Square150x150Logo="([^"]+)"') {
        $file = Join-Path $dir $Matches[1]
        if (Test-Path -LiteralPath $file) { return $file }
    }
    return ''
}

# The window itself, run in a runspace of its own (STA, its own message loop). It reads $sync, which the
# launcher's thread writes.
$script:PreloadWindowUi = {
    param($sync)
    try {
        Add-Type -AssemblyName System.Windows.Forms, System.Drawing
        if (-not ('VictoryPreloadNative' -as [type])) {
            Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class VictoryPreloadNative {
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern bool ReleaseCapture();
    [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr h, int msg, IntPtr w, IntPtr l);
    [DllImport("dwmapi.dll")] public static extern int DwmSetWindowAttribute(IntPtr h, int attr, ref int value, int size);
}
'@
        }
        # Sharp text at any display scale (the console is another process: it is not affected).
        [void][VictoryPreloadNative]::SetProcessDPIAware()
        [Windows.Forms.Application]::EnableVisualStyles()

        # Modern dark palette matching apps/victory/src/preload_ui.rs
        $bgCanvas = [Drawing.Color]::FromArgb(255, 14, 17, 23)        # #0E1117
        $bgElevated = [Drawing.Color]::FromArgb(230, 22, 27, 34)      # #161B22
        $border = [Drawing.Color]::FromArgb(255, 38, 44, 54)          # #262C36
        $accent = [Drawing.Color]::FromArgb(255, 59, 130, 246)        # #3B82F6
        $accentBright = [Drawing.Color]::FromArgb(255, 96, 165, 250)  # #60A5FA
        $doneGreen = [Drawing.Color]::FromArgb(255, 16, 185, 129)     # #10B981
        $white = [Drawing.Color]::FromArgb(255, 240, 246, 252)        # #F0F6FC
        $soft = [Drawing.Color]::FromArgb(255, 139, 148, 158)         # #8B949E
        $dim = [Drawing.Color]::FromArgb(255, 110, 118, 129)          # #6E7681

        # 16:9, 1120 wide at 100 % scale, never more than 62 % of the screen's width. $u: one layout pixel.
        $g0 = [Drawing.Graphics]::FromHwnd([IntPtr]::Zero); $dpi = $g0.DpiX / 96; $g0.Dispose()
        $wa = [Windows.Forms.Screen]::PrimaryScreen.WorkingArea
        $W = [int][Math]::Min(1120 * $dpi, $wa.Width * 0.62); $H = [int]($W * 9 / 16); $u = $W / 1120

        # The splash, cover-fitted, with the dark #0E1117 band the text sits on, drawn once.
        $back = New-Object Drawing.Bitmap($W, $H, [Drawing.Imaging.PixelFormat]::Format32bppPArgb)
        $g = [Drawing.Graphics]::FromImage($back)
        $g.Clear($bgCanvas)
        $g.InterpolationMode = 'HighQualityBicubic'; $g.PixelOffsetMode = 'HighQuality'
        if ($sync.Splash) {
            try {
                $img = [Drawing.Image]::FromFile($sync.Splash)
                $k = [Math]::Max($W / $img.Width, $H / $img.Height)
                $dw = $img.Width * $k; $dh = $img.Height * $k
                $g.DrawImage($img, [single](($W - $dw) / 2), [single](($H - $dh) / 2), [single]$dw, [single]$dh)
                $img.Dispose()
            } catch { }
        }
        $top = [int]($H * 0.54)
        $shade = New-Object Drawing.Drawing2D.LinearGradientBrush((New-Object Drawing.Rectangle(0, ($top - 1), $W, ($H - $top + 2))), $bgCanvas, $bgCanvas, [single]90)
        $blend = New-Object Drawing.Drawing2D.ColorBlend(3)
        $blend.Colors = [Drawing.Color[]]@([Drawing.Color]::FromArgb(0, $bgCanvas), [Drawing.Color]::FromArgb(228, $bgCanvas), [Drawing.Color]::FromArgb(250, $bgCanvas))
        $blend.Positions = [single[]]@(0, 0.42, 1)
        $shade.InterpolationColors = $blend
        $g.FillRectangle($shade, 0, $top, $W, $H - $top)
        $shade.Dispose()
        # Subtle electric-blue accent line across the top edge.
        $topBrush = New-Object Drawing.SolidBrush($accent)
        $g.FillRectangle($topBrush, 0, 0, $W, [int][Math]::Max(2, 3 * $u))
        $topBrush.Dispose()
        $g.Dispose()

        $px = [Drawing.GraphicsUnit]::Pixel; $regular = [Drawing.FontStyle]::Regular
        $fEyebrow = New-Object Drawing.Font('Segoe UI Semibold', [single](12.5 * $u), $regular, $px)
        $fTitle = New-Object Drawing.Font('Segoe UI Semibold', [single](29 * $u), $regular, $px)
        $fPercent = New-Object Drawing.Font('Consolas', [single](27 * $u), [Drawing.FontStyle]::Bold, $px)
        $fStats = New-Object Drawing.Font('Consolas', [single](13.5 * $u), $regular, $px)
        $fSkip = New-Object Drawing.Font('Segoe UI Semibold', [single](14.5 * $u), $regular, $px)
        $fDetail = New-Object Drawing.Font('Consolas', [single](11.5 * $u), $regular, $px)
        $sfL = [Drawing.StringFormat]::GenericTypographic.Clone()
        $sfL.FormatFlags = [Drawing.StringFormatFlags]::NoWrap -bor [Drawing.StringFormatFlags]::LineLimit
        $sfL.Trimming = [Drawing.StringTrimming]::EllipsisCharacter
        $sfR = $sfL.Clone(); $sfR.Alignment = [Drawing.StringAlignment]::Far

        # Layout, from the bottom up.
        $pad = 40 * $u; $wide = $W - 2 * $pad; $barH = 8 * $u
        $yDetail = $H - $pad - 14 * $u
        $yStats = $yDetail - 34 * $u
        $yBar = $yStats - 22 * $u
        $yTitle = $yBar - 50 * $u
        $yEyebrow = $yTitle - 22 * $u

        $view = @{ Shown = 0.0; SkipRect = $null; Hover = $false; WaitFrom = $null; NextCheck = [DateTime]::MinValue; Fading = $false }
        $clock = [Diagnostics.Stopwatch]::StartNew()

        function Write-Text($g, [string]$s, $font, $color, [single]$x, [single]$y, [single]$w, $sf) {
            $h = [single]($font.Height * 1.4)
            $shadow = New-Object Drawing.SolidBrush([Drawing.Color]::FromArgb(150, 0, 0, 0))
            $g.DrawString($s, $font, $shadow, (New-Object Drawing.RectangleF(($x + $u), ($y + $u), $w, $h)), $sf)
            $shadow.Dispose()
            $b = New-Object Drawing.SolidBrush($color)
            $g.DrawString($s, $font, $b, (New-Object Drawing.RectangleF($x, $y, $w, $h)), $sf)
            $b.Dispose()
        }
        function Get-Pill([single]$x, [single]$y, [single]$w, [single]$h) {
            if ($w -lt $h) { $w = $h }
            $p = New-Object Drawing.Drawing2D.GraphicsPath
            $p.AddArc($x, $y, $h, $h, 90, 180); $p.AddArc($x + $w - $h, $y, $h, $h, 270, 180); $p.CloseFigure()
            $p
        }
        function Format-Clock([double]$s) {
            $tot = [int][Math]::Floor([Math]::Max(0.0, $s))
            $hrs = [int][Math]::Floor($tot / 3600)
            $mins = [int][Math]::Floor(($tot % 3600) / 60)
            $rem = $tot % 60
            if ($hrs -gt 0) { '{0}:{1:00}:{2:00}' -f $hrs, $mins, $rem } else { '{0:00}:{1:00}' -f $mins, $rem }
        }
        function Format-Eta([double]$s) { '~{0} remaining' -f (Format-Clock ([Math]::Ceiling($s))) }
        function Format-Rate([double]$r, [string]$unit) {
            if ($r -ge 100.0) { '{0:N0} {1}/s' -f $r, $unit } else { '{0:N1} {1}/s' -f $r, $unit }
        }
        # How far the step is, 0 to 1, or -1 when it cannot be told.
        function Get-Fraction {
            if ($sync.Phase -ne 'preload') { return -1 }
            $total = [double]$sync.Total
            if ($total -le 0) { return -1 }
            [Math]::Min(1.0, [double]$sync.Done / $total)
        }

        $form = New-Object Windows.Forms.Form
        $form.FormBorderStyle = 'None'
        $form.StartPosition = 'CenterScreen'
        $form.ClientSize = New-Object Drawing.Size($W, $H)
        $form.Text = 'VIctory-MA: preloading shaders'
        $form.BackColor = $bgCanvas
        $form.KeyPreview = $true
        $form.GetType().GetProperty('DoubleBuffered', [Reflection.BindingFlags]'Instance,NonPublic').SetValue($form, $true, $null)
        if ($sync.Icon) {
            try {
                $logo = [Drawing.Image]::FromFile($sync.Icon)
                $small = New-Object Drawing.Bitmap($logo, 64, 64); $logo.Dispose()
                $form.Icon = [Drawing.Icon]::FromHandle($small.GetHicon())
            } catch { }
        }

        $skip = {
            if ($sync.Phase -ne 'preload' -or $sync.Skipped) { return }
            $answer = [Windows.Forms.MessageBox]::Show($form,
                "Stop the preload and start the game now?`n`nWhat is done so far is kept: the next preload goes on from there.",
                'Victory', 'YesNo', 'Question')
            if ($answer -ne 'Yes' -or $sync.Phase -ne 'preload') { return }
            $sync.Skipped = $true
            # `victory preload` is the launcher's child; /T takes the pipeline processes it started with it.
            Get-CimInstance Win32_Process -Filter "ParentProcessId=$($sync.HostPid) AND Name='victory.exe'" -ErrorAction SilentlyContinue |
                ForEach-Object { & taskkill.exe /T /F /PID $_.ProcessId 2>&1 | Out-Null }
            $form.Invalidate()
        }

        $form.Add_Paint({
            param($sender, $e)
            try {
                $g = $e.Graphics
                $g.DrawImageUnscaled($back, 0, 0)
                $g.SmoothingMode = 'AntiAlias'
                $g.TextRenderingHint = 'AntiAliasGridFit'
                $now = [DateTime]::UtcNow
                $phase = $sync.Phase; $step = [int]$sync.Step
                $fraction = Get-Fraction
                $view.SkipRect = $null

                if ($phase -eq 'preload') {
                    $eyebrow = 'PRELOADING SHADERS'
                    $title = switch ($step) {
                        1 { 'Translating Shaders' }
                        2 { 'Building Pipelines' }
                        default { 'Building GPU Pipeline Library' }
                    }
                    $done = [int]$sync.Done; $total = [int]$sync.Total
                    $unit = if ($step -eq 1) { if ($sync.FileMode) { 'files' } else { 'shaders' } } else { 'pipelines' }
                    $parts = @()
                    $parts += switch ($step) {
                        1 {
                            if ($sync.FileMode -and $total -gt 0) { '{0:N0} / {1:N0} files' -f $done, $total }
                            elseif ($total -gt 0) { '{0:N0} / {1:N0} shaders' -f $done, $total }
                            else { '{0:N0} shaders' -f $done }
                        }
                        2 {
                            if ($sync.Counted -and $total -eq 0) { 'none new to build' }
                            elseif ($total -gt 0) { '{0:N0} / {1:N0} pipelines' -f $done, $total }
                            else { 'counting pipelines' }
                        }
                        default {
                            if ($total -gt 0) { '{0:N0} / {1:N0} pipelines' -f $done, $total }
                            else { 'counting pipelines' }
                        }
                    }
                    if ($step -eq 2 -and [int]$sync.Failed -gt 0) { $parts += '{0:N0} failed' -f [int]$sync.Failed }
                    $inStep = ($now - $sync.StepBegan).TotalSeconds
                    $rate = [double]$sync.RateEma
                    if ($rate -le 0 -and $inStep -ge 1.0 -and $done -gt 0) { $rate = [double]$done / $inStep }
                    if ($rate -gt 0) { $parts += Format-Rate $rate $unit }
                    $parts += (Format-Clock ($now - $sync.Began).TotalSeconds) + ' elapsed'
                    if ($total -gt $done -and $done -gt 0 -and $inStep -ge 4.0 -and $rate -gt 0) {
                        $parts += Format-Eta (($total - $done) / $rate)
                    }
                    # (Characters past ASCII by their codes: Windows PowerShell reads a .ps1 without a BOM as ANSI.)
                    $stats = $parts -join "   $([char]0x00B7)   "
                    $detail = [string]$sync.Last
                    if ($sync.Skipped) { $title = 'Stopping the preload'; $stats = 'What is done so far is kept.' }
                } else {
                    $eyebrow = if ($sync.Ok) { 'SHADERS READY' } else { 'PRELOAD STOPPED' }
                    $title = 'Starting the game'
                    $stats = [string]$sync.Note
                    $detail = "This window closes when the game's window opens."
                }

                # Eyebrow, and the three steps on its right: done emerald, active primary, pending muted.
                Write-Text $g $eyebrow $fEyebrow $accentBright $pad $yEyebrow ($wide / 2) $sfL
                $cx = $W - $pad
                $names = '1 SHADERS', '2 PIPELINES', '3 LIBRARY'
                for ($i = 2; $i -ge 0; $i--) {
                    $size = $g.MeasureString($names[$i], $fEyebrow, [Drawing.PointF]::Empty, $sfL)
                    $cx -= $size.Width
                    $color = if ($phase -ne 'preload' -or $i + 1 -lt $step) { $doneGreen } elseif ($i + 1 -eq $step) { $white } else { $dim }
                    Write-Text $g $names[$i] $fEyebrow $color $cx $yEyebrow ($size.Width + 4 * $u) $sfL
                    $cx -= 22 * $u
                }

                # Title, and the step's percentage (XX.X%) on its right.
                $percentW = 0
                if ($fraction -ge 0) {
                    $percent = '{0:0.0}%' -f (100.0 * $view.Shown)
                    $percentW = $g.MeasureString('100.0%', $fPercent, [Drawing.PointF]::Empty, $sfL).Width
                    Write-Text $g $percent $fPercent $accentBright ($W - $pad - $percentW) $yTitle $percentW $sfR
                }
                Write-Text $g $title $fTitle $white $pad $yTitle ($wide - $percentW - 20 * $u) $sfL

                # The bar: elevated #161B22 track with #262C36 border and #3B82F6 -> #60A5FA active fill.
                $track = Get-Pill $pad $yBar $wide $barH
                $trackBrush = New-Object Drawing.SolidBrush($bgElevated)
                $trackPen = New-Object Drawing.Pen($border, [single](1 * $u))
                $g.FillPath($trackBrush, $track)
                $g.DrawPath($trackPen, $track)
                $trackBrush.Dispose(); $trackPen.Dispose()
                $fill = New-Object Drawing.Drawing2D.LinearGradientBrush((New-Object Drawing.RectangleF(($pad - 1), $yBar, ($wide + 2), $barH)), $accent, $accentBright, [single]0)
                if ($fraction -ge 0) {
                    if ($view.Shown -gt 0.002) { $g.FillPath($fill, (Get-Pill $pad $yBar ($wide * $view.Shown) $barH)) }
                } else {
                    $seg = 0.22 * $wide
                    $t = ($clock.Elapsed.TotalSeconds / 1.6) % 1
                    $g.SetClip($track)
                    $g.FillPath($fill, (Get-Pill ($pad - $seg + $t * ($wide + $seg)) $yBar $seg $barH))
                    $g.ResetClip()
                }
                $fill.Dispose(); $track.Dispose()

                # Stats, and Skip on their right while the preload runs.
                $skipW = 0
                if ($phase -eq 'preload' -and -not $sync.Skipped) {
                    $label = "Skip and start the game  $([char]0x203A)"
                    $skipW = $g.MeasureString($label, $fSkip, [Drawing.PointF]::Empty, $sfL).Width + 4 * $u
                    $view.SkipRect = New-Object Drawing.RectangleF(($W - $pad - $skipW - 8 * $u), ($yStats - 6 * $u), ($skipW + 16 * $u), (32 * $u))
                    $color = if ($view.Hover) { $white } else { $accentBright }
                    Write-Text $g $label $fSkip $color ($W - $pad - $skipW) $yStats $skipW $sfR
                }
                Write-Text $g $stats $fStats $soft $pad $yStats ($wide - $skipW - 24 * $u) $sfL
                Write-Text $g $detail $fDetail $dim $pad $yDetail $wide $sfL
            } catch { $sync.Error = "$_" }
        })

        $form.Add_MouseMove({
            param($sender, $e)
            $over = [bool]($view.SkipRect -and $view.SkipRect.Contains([single]$e.X, [single]$e.Y))
            $form.Cursor = if ($over) { [Windows.Forms.Cursors]::Hand } else { [Windows.Forms.Cursors]::Default }
            if ($over -ne $view.Hover) { $view.Hover = $over; $form.Invalidate() }
        })
        $form.Add_MouseDown({
            param($sender, $e)
            if ($e.Button -ne 'Left') { return }
            if ($view.SkipRect -and $view.SkipRect.Contains([single]$e.X, [single]$e.Y)) { & $skip; return }
            # Anywhere else drags the window.
            [void][VictoryPreloadNative]::ReleaseCapture()
            [void][VictoryPreloadNative]::SendMessage($form.Handle, 0xA1, [IntPtr]2, [IntPtr]::Zero)
        })
        $form.Add_KeyDown({ param($sender, $e) if ($e.KeyCode -eq 'Escape') { & $skip } })
        $form.Add_HandleCreated({
            # Windows 11's rounded corners (DWMWA_WINDOW_CORNER_PREFERENCE = round); refused, harmlessly, on 10.
            $round = 2
            [void][VictoryPreloadNative]::DwmSetWindowAttribute($form.Handle, 33, [ref]$round, 4)
        })
        # In front once when it opens (Windows may otherwise keep it behind the window in use), not after: a
        # long preload leaves the PC free for other things.
        $form.Add_Shown({
            $sync.Bounds = $form.Bounds; $sync.Hwnd = $form.Handle
            $form.TopMost = $true; $form.Activate(); $form.TopMost = $false
        })

        $timer = New-Object Windows.Forms.Timer
        $timer.Interval = 50
        $timer.Add_Tick({
            if ($sync.Close) { $timer.Stop(); $form.Close(); return }
            $target = Get-Fraction
            if ($target -ge 0) {
                # A step that went back to 0 starts again from there; otherwise ease toward it.
                if ($target -lt $view.Shown - 0.05) { $view.Shown = $target } else { $view.Shown += ($target - $view.Shown) * 0.15 }
            } else { $view.Shown = 0.0 }
            if ($sync.Phase -ne 'preload') {
                $now = [DateTime]::UtcNow
                if (-not $view.WaitFrom) { $view.WaitFrom = $now }
                if (-not $view.Fading -and $now -ge $view.NextCheck) {
                    $view.NextCheck = $now.AddSeconds(1)
                    $game = Get-Process victory -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
                    if ($game -or ($now - $view.WaitFrom).TotalSeconds -gt 180) { $view.Fading = $true }
                }
                if ($view.Fading) {
                    $o = $form.Opacity - 0.08
                    if ($o -le 0) { $timer.Stop(); $form.Close(); return }
                    $form.Opacity = $o
                }
            }
            $form.Invalidate()
        })
        $timer.Start()
        [void]$form.ShowDialog()
        $timer.Dispose(); $form.Dispose(); $back.Dispose()
    } catch {
        $sync.Error = "$_"
    }
}

# Opens the window and returns what Update-/Complete-/Close-PreloadWindow take, or $null when it cannot open.
# $StateFile keeps how many shaders the last preload translated: the first step's total next time.
function Start-PreloadWindow([string]$Splash, [string]$Icon, [string]$StateFile) {
    try {
        $now = [DateTime]::UtcNow
        $sync = [hashtable]::Synchronized(@{
                Splash = $Splash; Icon = $Icon; StateFile = $StateFile; HostPid = $PID
                Began = $now; StepBegan = $now; Phase = 'preload'; Step = 1; Done = 0; Total = 0; Counted = $false
                FileMode = $false; RateEma = 0.0; LastSampleTime = $null; LastSampleDone = 0
                Failed = 0; Last = ''; Note = ''; Ok = $false; Skipped = $false; Close = $false; Error = ''
            })
        if ($StateFile -and (Test-Path -LiteralPath $StateFile) -and (Get-Content -LiteralPath $StateFile -Raw) -match 'shaders=(\d+)') {
            $sync.Total = [int]$Matches[1]
        }
        $rs = [runspacefactory]::CreateRunspace()
        $rs.ApartmentState = 'STA'; $rs.ThreadOptions = 'ReuseThread'
        $rs.Open()
        $ps = [powershell]::Create(); $ps.Runspace = $rs
        [void]$ps.AddScript($script:PreloadWindowUi.ToString()).AddArgument($sync)
        $sync.Async = $ps.BeginInvoke()
        $sync.PowerShell = $ps
        return $sync
    } catch {
        Write-Host "No progress window ($($_.Exception.Message)); the preload's progress is below."
        return $null
    }
}

# Reads one line of `victory preload` (apps/victory/src/translate.rs `precompile`, warm.rs `run` and
# `into_library` print them).
function Update-PreloadWindow($sync, [string]$Line) {
    if (-not $sync) { return }
    # Colour codes (ESC [ ... m) left out: the log's coloured lines showed them raw (#166).
    $t = ($Line -replace '\x1b\[[0-9;]*[A-Za-z]', '').Trim()
    if (-not $t) { return }
    $now = [DateTime]::UtcNow
    $sampleRate = {
        param([int]$done)
        if ($done -le 0) { return }
        if ($null -eq $sync.LastSampleTime) {
            $sync.LastSampleTime = $now
            $sync.LastSampleDone = $done
            return
        }
        $prevDone = [int]$sync.LastSampleDone
        if ($done -gt $prevDone) {
            $dt = ($now - $sync.LastSampleTime).TotalSeconds
            if ($dt -ge 0.25) {
                $inst = ($done - $prevDone) / $dt
                $ema = [double]$sync.RateEma
                $sync.RateEma = if ($ema -gt 0.0) { 0.35 * $inst + 0.65 * $ema } else { $inst }
                $sync.LastSampleTime = $now
                $sync.LastSampleDone = $done
            }
        }
    }
    $step = {
        param([int]$n, [int]$total)
        $sync.Step = $n; $sync.Done = 0; $sync.Total = $total; $sync.Counted = $true; $sync.FileMode = $false
        $sync.StepBegan = $now; $sync.RateEma = 0.0; $sync.LastSampleTime = $null; $sync.LastSampleDone = 0
    }
    switch -regex ($t) {
        '^(\d+) shaders in the cache, file (\d+) of (\d+)' {
            $file = [int]$Matches[2]; $files = [int]$Matches[3]
            if (-not $sync.FileMode) {
                $sync.Step = 1; $sync.FileMode = $true; $sync.StepBegan = $now
                $sync.RateEma = 0.0; $sync.LastSampleTime = $null; $sync.LastSampleDone = 0
            }
            $sync.Done = $file; $sync.Total = $files; $sync.Counted = $true
            & $sampleRate $file
            break
        }
        '^(\d+) shaders in the cache(?: \([^)]*\))?, (\d+) do not translate' {
            $n = [int]$Matches[1]
            if (-not $sync.FileMode) { $sync.Done = $n; $sync.Total = $n }
            elseif ($sync.Total -gt 0) { $sync.Done = $sync.Total }
            if ($sync.StateFile) { try { Set-Content -LiteralPath $sync.StateFile -Value "shaders=$n" -Encoding ascii } catch { } }
            break
        }
        '^(\d+) shaders in the cache, \d+ s$' {
            $n = [int]$Matches[1]; $sync.Done = $n
            if ($n -gt [int]$sync.Total) { $sync.Total = 0 }   # more than last time: no telling how many more
            & $sampleRate $n
            break
        }
        '^\d+ pipelines known, .*; (\d+) to make' { & $step 2 ([int]$Matches[1]); break }
        '^(\d+) of (\d+), \d+ s$' {
            $d = [int]$Matches[1]; $sync.Done = $d; $sync.Total = [int]$Matches[2]
            & $sampleRate $d
            break
        }
        '^(\d+) made in \d+ s' { if ($sync.Step -eq 2) { $sync.Done = $sync.Total }; break }
        '^pipeline \d+ .*: ' { $sync.Failed = [int]$sync.Failed + 1; break }
        '^(?:host pipeline library: making|into the pipeline library:) (\d+) pipelines' { & $step 3 ([int]$Matches[1]); break }
        '^(\d+) of (\d+) in the library, ' {
            $d = [int]$Matches[1]; $sync.Done = $d; $sync.Total = [int]$Matches[2]
            & $sampleRate $d
            break
        }
        '^(\d+) of (\d+) in the pipeline library in' { $sync.Done = $sync.Total; break }
    }
    # The log's time and level are left out.
    $sync.Last = $t -replace '^\S+Z\s+(TRACE|DEBUG|INFO|WARN|ERROR)\s+', ''
}

# The preload is over: the window says so, then fades when the game's window opens.
function Complete-PreloadWindow($sync, [string]$Note, [bool]$Ok) {
    if (-not $sync) { return }
    $sync.Note = $Note; $sync.Ok = $Ok; $sync.Phase = 'starting'
}

function Close-PreloadWindow($sync) {
    if ($sync) { $sync.Close = $true }
}
