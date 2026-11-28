<# : batch portion
@echo off
set "YADL_SCRIPT=%~f0"
powershell -NoProfile -ExecutionPolicy Bypass -STA -Command "iex ([IO.File]::ReadAllText($env:YADL_SCRIPT, [Text.Encoding]::UTF8))"
exit /b
#>

# ============================================================
#  Загрузчик Яндекс Диска
#  Вставь публичную ссылку, отметь, что скачать, выбери папку.
#  Недокачанное продолжится при следующем запуске.
# ============================================================

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms, System.Drawing

try {
    Add-Type -Name Native -Namespace YaDl -MemberDefinition @'
[DllImport("kernel32.dll")] public static extern int SetThreadExecutionState(int esFlags);
[DllImport("user32.dll")]   public static extern bool SetProcessDPIAware();
[DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow();
[DllImport("user32.dll")]   public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
'@
} catch {}
try { [void][YaDl.Native]::ShowWindow([YaDl.Native]::GetConsoleWindow(), 0) } catch {}
try { [void][YaDl.Native]::SetProcessDPIAware() } catch {}

[System.Windows.Forms.Application]::EnableVisualStyles()
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
[Net.ServicePointManager]::DefaultConnectionLimit = 10

$Api = 'https://cloud-api.yandex.net/v1/disk/public/resources'
$S = @{
    Busy = $false; Stop = $false; CloseAfter = $false; Guard = $false
    Key = ''; Base = ''; RootName = ''; DirCount = 0; FileCount = 0
    Speed = [double]0; DoneBytes = [int64]0; Total = [int64]0; LastDest = ''
    LoadedLink = ''; SelLink = ''; Unchecked = @(); Pending = $false; PendingLink = ''
    Fresh = (New-Object System.Collections.Hashtable)
}
$Chunk = [int64]32MB   # каждые 32 МБ данные принудительно сбрасываются на диск
$SettingsFile = Join-Path $env:APPDATA 'YaDiskLoader\settings.json'

# ---------------- helpers ----------------

function Fmt([double]$b) {
    if ($b -ge 1GB) { return '{0:N2} ГБ' -f ($b / 1GB) }
    if ($b -ge 1MB) { return '{0:N1} МБ' -f ($b / 1MB) }
    return '{0:N0} КБ' -f ($b / 1KB)
}

function FmtTime([double]$sec) {
    if ($sec -le 0 -or [double]::IsInfinity($sec) -or [double]::IsNaN($sec)) { return '—' }
    $t = [TimeSpan]::FromSeconds([math]::Round($sec))
    if ($t.TotalHours -ge 1) { return '{0} ч {1:D2} мин' -f [int][math]::Floor($t.TotalHours), $t.Minutes }
    if ($t.TotalMinutes -ge 1) { return '{0} мин {1:D2} с' -f $t.Minutes, $t.Seconds }
    return '{0} с' -f $t.Seconds
}

function Clean-Name([string]$name) {
    foreach ($c in [IO.Path]::GetInvalidFileNameChars()) { $name = $name.Replace([string]$c, '_') }
    $name = $name.Trim().TrimEnd('.', ' ')
    if (-not $name) { $name = '_' }
    return $name
}

function NatKey([string]$txt) {
    return [regex]::Replace($txt.ToLowerInvariant(), '\d+', { param($m) $m.Value.PadLeft(12, '0') })
}

function Parse-Link([string]$link) {
    $link = $link.Trim().Trim('"')
    if ($link -notmatch '^https?://') { $link = 'https://' + $link }
    $base = ''
    if ($link -match '^(https?://[^/]+/(?:d|i)/[^/?#]+)(/[^?#]*)?') {
        $key = $Matches[1]
        if ($Matches[2] -and $Matches[2].Trim('/')) { $base = '/' + [uri]::UnescapeDataString($Matches[2].Trim('/')) }
    } else {
        $key = $link
    }
    return @{ Key = $key; Base = $base }
}

function Get-HttpCode($err) {
    $ex = $err.Exception
    while ($ex) {
        if ($ex -is [Net.WebException] -and $ex.Response) { return [int]$ex.Response.StatusCode }
        $ex = $ex.InnerException
    }
    return 0
}

function Pump { [System.Windows.Forms.Application]::DoEvents() }

# Самое внутреннее (понятное) сообщение об ошибке.
function ErrMsg($err) {
    $ex = $err.Exception
    while ($ex.InnerException) { $ex = $ex.InnerException }
    return $ex.Message
}

# Ждёт сетевую операцию, не замораживая окно. Умеет «Стоп» и таймаут.
function Await($task, [int]$TimeoutSec, $req) {
    $h = ([IAsyncResult]$task).AsyncWaitHandle
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while (-not $h.WaitOne(10)) {
        Pump
        if ($S.Stop) { try { $req.Abort() } catch {}; throw 'Остановлено' }
        if ($sw.Elapsed.TotalSeconds -gt $TimeoutSec) {
            try { $req.Abort() } catch {}
            throw (New-Object Net.WebException(('Сервер не отвечает {0} с' -f $TimeoutSec), $null))
        }
    }
    try { return $task.GetAwaiter().GetResult() }
    catch {
        $ex = $_.Exception
        while ($ex -and -not ($ex -is [Net.WebException])) { $ex = $ex.InnerException }
        if ($ex) { throw $ex }
        throw (New-Object Net.WebException((ErrMsg $_), $_.Exception))
    }
}

# Ошибка сети (нет связи, DNS, обрыв, таймаут), а не ошибка файла или диска?
function Is-NetErr($err) {
    $ex = $err.Exception
    while ($ex) {
        if ($ex -is [Net.WebException]) { return (-not $ex.Response) }
        $ex = $ex.InnerException
    }
    return $false
}

function Http-GetJson([string]$Uri) {
    $req = [Net.HttpWebRequest]::Create($Uri)
    $req.UserAgent = 'YaDiskLoader'
    $req.Accept = 'application/json'
    $resp = Await ($req.GetResponseAsync()) 60 $req
    try {
        $sr = New-Object IO.StreamReader($resp.GetResponseStream(), [Text.Encoding]::UTF8)
        $txt = Await ($sr.ReadToEndAsync()) 60 $req
    } finally { $resp.Close() }
    return $txt | ConvertFrom-Json
}

function Wait-UI([double]$sec) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.Elapsed.TotalSeconds -lt $sec -and -not $S.Stop) { Pump; Start-Sleep -Milliseconds 50 }
}

function Set-Status([string]$text) { $lblStatus.Text = $text; Pump }

function Log([string]$text) {
    $tbLog.AppendText(('[{0:HH:mm:ss}] {1}' -f (Get-Date), $text) + "`r`n")
}

# Запрос к API Яндекса. Пока нет связи — ждёт и повторяет (до нажатия «Стоп»).
function Invoke-Api([string]$Uri) {
    while ($true) {
        try { return Http-GetJson $Uri }
        catch {
            $code = Get-HttpCode $_
            if ($code -ge 400 -and $code -lt 500 -and $code -ne 429) { throw }
            if ($S.Stop) { throw 'Остановлено' }
            Set-Status ('Нет связи с Яндексом ({0}). Повтор через 10 с…' -f (ErrMsg $_))
            Wait-UI 10
            if ($S.Stop) { throw 'Остановлено' }
        }
    }
}

function Get-Resource([string]$Path, [int]$Offset) {
    $u = "$Api`?public_key=$([uri]::EscapeDataString($S.Key))&limit=200&offset=$Offset"
    if ($Path) { $u += '&path=' + [uri]::EscapeDataString($Path) }
    return Invoke-Api $u
}

function Get-Items([string]$Path) {
    $all = New-Object System.Collections.ArrayList
    $offset = 0
    do {
        $r = Get-Resource $Path $offset
        foreach ($i in $r._embedded.items) { [void]$all.Add($i) }
        $offset += 200
        Pump
    } while ($offset -lt [int]$r._embedded.total)
    return $all.ToArray()
}

# ---------------- tree ----------------

function New-FileNode($name, $path, [int64]$size) {
    $n = New-Object System.Windows.Forms.TreeNode
    $n.Text = '{0}    ({1})' -f $name, (Fmt $size)
    $n.Tag = @{ Dir = $false; Name = $name; Path = $path; Size = $size }
    $n.Checked = $true
    return $n
}

function Fill-Tree($nodes, [string]$Path) {
    $sum = [int64]0
    $items = @(Get-Items $Path) | Sort-Object @{ e = { $_.type -ne 'dir' } }, @{ e = { NatKey $_.name } }
    foreach ($it in $items) {
        if ($S.Stop) { throw 'Остановлено' }
        if ($it.type -eq 'dir') {
            $S.DirCount++
            Set-Status ('Читаю список… папок: {0}, файлов: {1}' -f $S.DirCount, $S.FileCount)
            $n = New-Object System.Windows.Forms.TreeNode
            $n.Tag = @{ Dir = $true; Name = $it.name; Path = $it.path; Size = [int64]0 }
            $n.Checked = $true
            $sz = Fill-Tree $n.Nodes $it.path
            $n.Tag.Size = $sz
            $n.Text = '{0}    ({1})' -f $it.name, (Fmt $sz)
        } else {
            $S.FileCount++
            $sz = [int64]$it.size
            $n = New-FileNode $it.name $it.path $sz
        }
        [void]$nodes.Add($n)
        $sum += $sz
    }
    return $sum
}

function Set-Checked($nodes, [bool]$v) {
    foreach ($n in $nodes) { $n.Checked = $v; Set-Checked $n.Nodes $v }
}

# Оставляет отмеченными только чётные (want=0) или нечётные (want=1) нумерованные папки.
# Решение принимается на первой нумерованной папке в каждой ветке, глубже не лезем.
function Apply-Parity($nodes, [int]$want) {
    foreach ($n in $nodes) {
        if (-not $n.Tag.Dir) { continue }
        if ($n.Tag.Name -match '^\s*(\d+)') {
            $digits = $Matches[1]
            $v = ([int]::Parse($digits.Substring($digits.Length - 1)) % 2) -eq $want
            $n.Checked = $v
            Set-Checked $n.Nodes $v
        } else {
            Apply-Parity $n.Nodes $want
        }
    }
}

# Ставит галочки по сохранённому списку снятых; возвращает true, если в ветке отмечено всё.
function Restore-Checks($nodes, $set) {
    $allOn = $true
    foreach ($n in $nodes) {
        if ($n.Tag.Dir) { $v = [bool](Restore-Checks $n.Nodes $set) }
        else { $v = -not $set.ContainsKey([string]$n.Tag.Path) }
        $n.Checked = $v
        if (-not $v) { $allOn = $false }
    }
    return $allOn
}

function Get-Unchecked($nodes, $list) {
    foreach ($n in $nodes) {
        if ($n.Tag.Dir) { Get-Unchecked $n.Nodes $list }
        elseif (-not $n.Checked) { [void]$list.Add([string]$n.Tag.Path) }
    }
}

function Collect-Checked($nodes, $list) {
    foreach ($n in $nodes) {
        if ($n.Tag.Dir) { Collect-Checked $n.Nodes $list }
        elseif ($n.Checked) { [void]$list.Add($n.Tag) }
    }
}

function Update-Summary {
    $list = New-Object System.Collections.ArrayList
    Collect-Checked $tree.Nodes $list
    $sum = [int64]0; foreach ($f in $list) { $sum += $f.Size }
    $lblSel.Text = 'Выбрано: {0} файлов, {1}' -f $list.Count, (Fmt $sum)
}

function Bulk([scriptblock]$action) {
    if ($S.Busy -or $tree.Nodes.Count -eq 0) { return }
    $S.Guard = $true
    $tree.BeginUpdate()
    try { & $action } finally { $tree.EndUpdate(); $S.Guard = $false }
    Update-Summary
}

# ---------------- download ----------------

function Get-LocalPath($f, [string]$destRoot) {
    $rel = [string]$f.Path
    if ($S.Base -and $rel.StartsWith($S.Base)) { $rel = $rel.Substring($S.Base.Length) }
    $parts = @($rel.Split('/') | Where-Object { $_ -ne '' } | ForEach-Object { Clean-Name $_ })
    if ($parts.Count -eq 0) { $parts = @(Clean-Name $f.Name) }   # ссылка на один файл
    $p = $destRoot
    foreach ($x in $parts) { $p = [IO.Path]::Combine($p, $x) }
    return $p
}

function Get-PartLen($f) {
    $part = $f.Local + '.part'
    if ([IO.File]::Exists($part)) { return (New-Object IO.FileInfo $part).Length }
    return [int64]0
}

function Show-Progress($f, [int64]$cur, [int]$idx, [int]$count) {
    $all = $S.DoneBytes + $cur
    $pa = 100.0 * $all / [math]::Max([double]1, [double]$S.Total)
    $pc = 100.0 * $cur / [math]::Max([double]1, [double]$f.Size)
    $pbAll.Value = [int][math]::Min([double]1000, $pa * 10)
    $pbCur.Value = [int][math]::Min([double]1000, $pc * 10)
    $spd = $S.Speed
    $spdTxt = if ($spd -gt 0) { (Fmt $spd) + '/с' } else { '—' }
    $etaAll = if ($spd -gt 0) { FmtTime (($S.Total - $all) / $spd) } else { '—' }
    $etaCur = if ($spd -gt 0) { FmtTime (($f.Size - $cur) / $spd) } else { '—' }
    $lblAll.Text = 'Всего: {0} из {1}  ({2:N1}%)   ·   файл {3} из {4}   ·   {5}   ·   осталось {6}' -f (Fmt $all), (Fmt $S.Total), $pa, $idx, $count, $spdTxt, $etaAll
    $lblCur.Text = 'Сейчас: {0}   —   {1} из {2}  ({3:N0}%)   ·   осталось {4}' -f $f.Name, (Fmt $cur), (Fmt $f.Size), $pc, $etaCur
    $form.Text = '{0:N0}% — Загрузчик Яндекс Диска' -f $pa
}

# Качает один файл в «имя.part», докачивает с места обрыва, в конце переименовывает.
function Download-File($f, [int]$idx, [int]$count) {
    $final = $f.Local
    $part = $final + '.part'
    [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($final))

    if ([IO.File]::Exists($final)) {
        $len = (New-Object IO.FileInfo $final).Length
        if ($len -eq $f.Size) { return }
        # недокачанный файл от старых загрузок без .part — продолжаем его
        if ($len -lt $f.Size -and -not [IO.File]::Exists($part)) { [IO.File]::Move($final, $part) }
    }

    $have = Get-PartLen $f
    if ($have -gt $f.Size) { [IO.File]::Delete($part); $have = [int64]0 }

    # .part остался с прошлого запуска (может, комп выключился). Хвост мог не успеть
    # лечь на диск, поэтому откатываемся назад до надёжной контрольной точки.
    if ($have -gt 0 -and -not $S.Fresh.ContainsKey($part)) {
        $safe = [int64][math]::Max([double]0, [math]::Floor($have / $Chunk) - 1) * $Chunk
        $fs = New-Object IO.FileStream($part, [IO.FileMode]::Open, [IO.FileAccess]::Write)
        try { $fs.SetLength($safe) } finally { $fs.Close() }
        $have = $safe
    }
    $S.Fresh[$part] = $true

    if ($have -lt $f.Size -or $f.Size -eq 0) {
        $u = "$Api/download?public_key=$([uri]::EscapeDataString($S.Key))"
        if ($f.Path) { $u += '&path=' + [uri]::EscapeDataString($f.Path) }
        $href = (Invoke-Api $u).href

        $req = [Net.HttpWebRequest]::Create($href)
        $req.Timeout = 30000
        $req.ReadWriteTimeout = 30000
        $req.UserAgent = 'YaDiskLoader'
        if ($have -gt 0) { $req.AddRange([int64]$have) }

        $resp = Await ($req.GetResponseAsync()) 60 $req
        try {
            if ($have -gt 0 -and [int]$resp.StatusCode -ne 206) { $have = [int64]0 }   # сервер не дал докачку — с нуля
            $mode = if ($have -gt 0) { [IO.FileMode]::Append } else { [IO.FileMode]::Create }
            $out = New-Object IO.FileStream($part, $mode, [IO.FileAccess]::Write, [IO.FileShare]::Read, 1MB)
            try {
                $in = $resp.GetResponseStream()
                $buf = New-Object byte[] (256KB)
                $cur = $have
                $sw = [Diagnostics.Stopwatch]::StartNew()
                $lastT = 0.0; $lastB = $cur; $lastP = 0.0
                Show-Progress $f $cur $idx $count
                while ($true) {
                    $n = [int](Await ($in.ReadAsync($buf, 0, $buf.Length)) 60 $req)
                    if ($n -le 0) { break }
                    $out.Write($buf, 0, $n)
                    $cur += $n
                    if ([math]::Floor($cur / $Chunk) -gt [math]::Floor(($cur - $n) / $Chunk)) { $out.Flush($true) }
                    $t = $sw.Elapsed.TotalSeconds
                    if ($t - $lastT -ge 0.4) {
                        $inst = ($cur - $lastB) / ($t - $lastT)
                        $S.Speed = if ($S.Speed -le 0) { $inst } else { 0.8 * $S.Speed + 0.2 * $inst }
                        $lastT = $t; $lastB = $cur
                        Show-Progress $f $cur $idx $count
                    }
                    if ($t - $lastP -ge 0.05) { Pump; $lastP = $t }
                    if ($S.Stop) { throw 'Остановлено' }
                }
                $out.Flush($true)
                $in.Close()
            } finally { $out.Close() }
        } finally { $resp.Close() }

        $got = Get-PartLen $f
        if ($got -ne $f.Size) { throw (New-Object Net.WebException(('Связь оборвалась: получено {0} из {1}' -f (Fmt $got), (Fmt $f.Size)), $null)) }
    }

    if ([IO.File]::Exists($final)) { [IO.File]::Delete($final) }
    [IO.File]::Move($part, $final)
}

function Run-Download {
    $list = New-Object System.Collections.ArrayList
    Collect-Checked $tree.Nodes $list
    if ($list.Count -eq 0) { [void][Windows.Forms.MessageBox]::Show('Ничего не отмечено.', 'Загрузчик'); return }
    $dest = $tbDest.Text.Trim().Trim('"')
    if (-not $dest) { [void][Windows.Forms.MessageBox]::Show('Укажи папку, куда скачивать.', 'Загрузчик'); return }
    if ($cbSub.Checked) { $dest = [IO.Path]::Combine($dest, (Clean-Name $S.RootName)) }
    [void][IO.Directory]::CreateDirectory($dest)
    $S.LastDest = $dest
    $S.Pending = $true; $S.PendingLink = $S.LoadedLink
    Save-Settings

    $files = @()
    foreach ($t in $list) {
        $files += [pscustomobject]@{ Name = $t.Name; Path = $t.Path; Size = [int64]$t.Size; Local = (Get-LocalPath $t $dest) }
    }
    $S.Total = [int64]0; foreach ($f in $files) { $S.Total += $f.Size }
    $S.DoneBytes = [int64]0
    $S.Speed = [double]0

    # что уже скачано полностью
    $todo = @()
    foreach ($f in $files) {
        if ([IO.File]::Exists($f.Local) -and (New-Object IO.FileInfo $f.Local).Length -eq $f.Size) { $S.DoneBytes += $f.Size }
        else { $todo += $f }
    }
    $need = $S.Total - $S.DoneBytes
    Log ('Скачиваю в: {0}' -f $dest)
    Log ('Файлов: {0} ({1}). Уже есть: {2}. Осталось: {3} ({4})' -f $files.Count, (Fmt $S.Total), ($files.Count - $todo.Count), $todo.Count, (Fmt $need))

    try {
        $free = (New-Object IO.DriveInfo ([IO.Path]::GetPathRoot($dest))).AvailableFreeSpace
        if ($free -lt $need) {
            $a = [Windows.Forms.MessageBox]::Show(('На диске свободно {0}, а нужно ещё {1}. Всё равно начать?' -f (Fmt $free), (Fmt $need)), 'Мало места', 'YesNo', 'Warning')
            if ($a -ne 'Yes') { return }
        }
    } catch {}

    try { [void][YaDl.Native]::SetThreadExecutionState([int]::MinValue + 1) } catch {}   # не засыпать во время загрузки
    $errors = New-Object System.Collections.ArrayList
    $okCount = 0
    try {
        $i = $files.Count - $todo.Count
        $netSince = $null
        foreach ($f in $todo) {
            if ($S.Stop) { break }
            $i++
            $fails = 0
            while ($true) {
                $before = Get-PartLen $f
                try {
                    Download-File $f $i $files.Count
                    $S.DoneBytes += $f.Size
                    $okCount++
                    if ($netSince) { Log 'Связь восстановилась.'; $netSince = $null }
                    Log ('Готово: {0}  ({1})' -f $f.Path.TrimStart('/'), (Fmt $f.Size))
                    break
                } catch {
                    if ($S.Stop) { break }
                    if (Is-NetErr $_) {
                        # нет связи — не бросаем файл, просто ждём, сколько понадобится
                        $em = ErrMsg $_
                        if ((Get-PartLen $f) -gt $before -and $netSince) { Log 'Связь восстановилась.'; $netSince = $null }
                        if (-not $netSince) {
                            $netSince = Get-Date
                            Log ('Нет связи с Яндексом ({0}). Жду и пробую каждые 10 с — делать ничего не нужно.' -f $em)
                        }
                        $waited = ((Get-Date) - $netSince).TotalSeconds
                        $hint = if ($waited -gt 60) { ' Если так долго — проверь интернет или поменяй DNS на 77.88.8.8.' } else { '' }
                        Set-Status ('Нет связи с Яндексом уже {0}. Пробую снова каждые 10 с…{1}' -f (FmtTime $waited), $hint)
                        Wait-UI 10
                        if ($S.Stop) { break }
                        continue
                    }
                    if ((Get-PartLen $f) -gt $before) { $fails = 0 } else { $fails++ }
                    if ($fails -ge 10) {
                        [void]$errors.Add($f.Path)
                        Log ('НЕ СКАЧАЛСЯ: {0} — {1}' -f $f.Path.TrimStart('/'), (ErrMsg $_))
                        break
                    }
                    Log ('Сбой на {0}: {1}. Повтор через 10 с с того же места' -f $f.Name, (ErrMsg $_))
                    Set-Status 'Сбой связи, жду 10 с и продолжаю…'
                    Wait-UI 10
                    if ($S.Stop) { break }
                }
            }
        }
    } finally {
        try { [void][YaDl.Native]::SetThreadExecutionState([int]::MinValue) } catch {}
    }

    $form.Text = 'Загрузчик Яндекс Диска'
    if ($S.Stop) {
        Set-Status 'Остановлено. Нажми «Скачать» ещё раз — продолжит с того же места.'
        Log 'Остановлено пользователем.'
        return
    }
    $pbAll.Value = 1000
    if ($errors.Count -eq 0) {
        $S.Pending = $false; Save-Settings
        Set-Status 'Готово! Всё скачано.'
        [System.Media.SystemSounds]::Asterisk.Play()
        [void][Windows.Forms.MessageBox]::Show(('Готово! Всё скачано в:{0}{1}' -f "`n", $dest), 'Загрузчик', 'OK', 'Information')
    } else {
        Set-Status ('Готово с ошибками: не скачалось {0}. Нажми «Скачать» ещё раз, чтобы повторить.' -f $errors.Count)
        [void][Windows.Forms.MessageBox]::Show(('Не скачалось файлов: {0}. Список — в журнале внизу.{1}Нажми «Скачать» ещё раз, чтобы повторить.' -f $errors.Count, "`n"), 'Загрузчик', 'OK', 'Warning')
    }
}

function Load-Link {
    $link = $tbLink.Text.Trim()
    $p = Parse-Link $link
    if (-not $tbLink.Text.Trim()) { [void][Windows.Forms.MessageBox]::Show('Вставь ссылку на Яндекс Диск.', 'Загрузчик'); return }
    $S.Key = $p.Key; $S.Base = $p.Base
    $S.DirCount = 0; $S.FileCount = 0
    $tree.Nodes.Clear()
    $lblSel.Text = ''
    Set-Status 'Открываю ссылку…'
    try { $root = Get-Resource $S.Base 0 }
    catch {
        if ($S.Stop) { throw }
        $code = Get-HttpCode $_
        if ($code -eq 404 -or $code -eq 403) { throw 'Ссылка не найдена: она удалена, неправильная или закрыта паролем.' }
        throw
    }
    $S.RootName = [string]$root.name
    $cbSub.Text = 'Создать внутри папку «{0}»' -f $S.RootName

    $tree.BeginUpdate()
    try {
        if ($root.type -eq 'file') {
            [void]$tree.Nodes.Add((New-FileNode $root.name '' ([int64]$root.size)))
            $cbSub.Checked = $false
        } else {
            [void](Fill-Tree $tree.Nodes $S.Base)
        }
        foreach ($n in $tree.Nodes) { if ($n.Tag.Dir) { $n.Expand() } }
        $restored = $false
        if ($S.SelLink -and $S.SelLink -eq $link -and @($S.Unchecked).Count -gt 0) {
            $set = New-Object System.Collections.Hashtable
            foreach ($x in @($S.Unchecked)) { $set[[string]$x] = $true }
            $S.Guard = $true
            try { [void](Restore-Checks $tree.Nodes $set) } finally { $S.Guard = $false }
            $restored = $true
        }
    } finally { $tree.EndUpdate() }
    $S.LoadedLink = $link
    Update-Summary
    $msg = 'Готово к скачиванию: «{0}» — папок {1}, файлов {2}. Отметь нужное и нажми «Скачать».' -f $S.RootName, $S.DirCount, $S.FileCount
    if ($restored) { $msg = 'Галочки восстановлены как в прошлый раз. ' + $msg }
    Set-Status $msg
    Save-Settings
}

# ---------------- settings ----------------

function Save-Settings {
    try {
        [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($SettingsFile))
        if ($tree.Nodes.Count -gt 0 -and $S.LoadedLink) {
            $un = New-Object System.Collections.ArrayList
            Get-Unchecked $tree.Nodes $un
            $S.Unchecked = $un.ToArray(); $S.SelLink = $S.LoadedLink
        }
        $o = @{
            Link = $tbLink.Text; Dest = $tbDest.Text; MakeSub = $cbSub.Checked
            SelLink = $S.SelLink; Unchecked = @($S.Unchecked); Pending = $S.Pending; PendingLink = $S.PendingLink
        } | ConvertTo-Json -Depth 3
        [IO.File]::WriteAllText($SettingsFile, $o, [Text.Encoding]::UTF8)
    } catch {}
}

function Load-Settings {
    try {
        if ([IO.File]::Exists($SettingsFile)) {
            $o = [IO.File]::ReadAllText($SettingsFile, [Text.Encoding]::UTF8) | ConvertFrom-Json
            if ($o.Link) { $tbLink.Text = $o.Link }
            if ($o.Dest) { $tbDest.Text = $o.Dest }
            if ($null -ne $o.MakeSub) { $cbSub.Checked = [bool]$o.MakeSub }
            if ($o.SelLink) { $S.SelLink = [string]$o.SelLink; $S.Unchecked = @($o.Unchecked | Where-Object { $_ }) }
            if ($o.Pending -and $o.PendingLink) { $S.Pending = $true; $S.PendingLink = [string]$o.PendingLink }
        }
    } catch {}
    try {
        $clip = [Windows.Forms.Clipboard]::GetText().Trim()
        if ($clip -match '^(https?://)?(disk\.yandex\.\w+|yadi\.sk)/') { $tbLink.Text = $clip }
    } catch {}
    if (-not $tbDest.Text) { $tbDest.Text = Join-Path $env:USERPROFILE 'Downloads' }
}

# ---------------- UI ----------------

function Set-Busy([bool]$b) {
    $S.Busy = $b
    foreach ($c in @($tbLink, $btnOpen, $btnAll, $btnNone, $btnEven, $btnOdd, $tbDest, $btnBrowse, $cbSub, $btnGo)) { $c.Enabled = -not $b }
    $tree.Enabled = -not $b
    $btnStop.Enabled = $b
    if ($b) { $S.Stop = $false; $form.Cursor = [Windows.Forms.Cursors]::AppStarting } else { $form.Cursor = [Windows.Forms.Cursors]::Default }
}

function Run-Guarded([scriptblock]$job) {
    if ($S.Busy) { return }
    Set-Busy $true
    try { & $job }
    catch {
        if (-not $S.Stop) {
            $m = ErrMsg $_
            Set-Status ('Ошибка: ' + $m)
            [void][Windows.Forms.MessageBox]::Show($m, 'Ошибка', 'OK', 'Error')
        } else { Set-Status 'Остановлено.' }
    }
    finally {
        Set-Busy $false
        if ($S.CloseAfter) { $form.Close() }
    }
}

function New-Btn([string]$text, [int]$x, [int]$y, [int]$w, [int]$h, $anchor) {
    $b = New-Object Windows.Forms.Button
    $b.Text = $text; $b.Location = New-Object Drawing.Point($x, $y); $b.Size = New-Object Drawing.Size($w, $h)
    $b.Anchor = $anchor
    $form.Controls.Add($b)
    return $b
}
function New-Lbl([string]$text, [int]$x, [int]$y, [int]$w, $anchor) {
    $l = New-Object Windows.Forms.Label
    $l.Text = $text; $l.Location = New-Object Drawing.Point($x, $y); $l.Size = New-Object Drawing.Size($w, 20)
    $l.Anchor = $anchor; $l.AutoEllipsis = $true
    $form.Controls.Add($l)
    return $l
}

$TL = 'Top, Left'; $TLR = 'Top, Left, Right'; $TR = 'Top, Right'
$BL = 'Bottom, Left'; $BLR = 'Bottom, Left, Right'; $BR = 'Bottom, Right'; $ALL = 'Top, Bottom, Left, Right'

$form = New-Object Windows.Forms.Form
$form.Text = 'Загрузчик Яндекс Диска'
$form.Font = New-Object Drawing.Font('Segoe UI', 9)
$form.AutoScaleDimensions = New-Object Drawing.SizeF(96, 96)
$form.AutoScaleMode = 'Dpi'
$form.ClientSize = New-Object Drawing.Size(760, 720)
$form.MinimumSize = New-Object Drawing.Size(640, 600)
$form.StartPosition = 'CenterScreen'
try { $form.Icon = [Drawing.Icon]::ExtractAssociatedIcon((Get-Command powershell.exe).Source) } catch {}

[void](New-Lbl 'Ссылка на Яндекс Диск:' 12 12 400 $TL)
$tbLink = New-Object Windows.Forms.TextBox
$tbLink.Location = New-Object Drawing.Point(12, 34); $tbLink.Size = New-Object Drawing.Size(616, 24); $tbLink.Anchor = $TLR
$form.Controls.Add($tbLink)
$btnOpen = New-Btn 'Открыть' 636 32 112 28 $TR

[void](New-Lbl 'Что скачать (сними галочки с ненужного):' 12 72 300 $TL)
$btnAll  = New-Btn 'Все'      388 68 80 26 $TR
$btnNone = New-Btn 'Ничего'   472 68 80 26 $TR
$btnEven = New-Btn 'Чётные'   556 68 94 26 $TR
$btnOdd  = New-Btn 'Нечётные' 654 68 94 26 $TR

$tree = New-Object Windows.Forms.TreeView
$tree.Location = New-Object Drawing.Point(12, 100); $tree.Size = New-Object Drawing.Size(736, 290); $tree.Anchor = $ALL
$tree.CheckBoxes = $true; $tree.HideSelection = $false
$form.Controls.Add($tree)

$lblSel = New-Lbl '' 12 396 736 $BLR

[void](New-Lbl 'Куда скачать:' 12 424 300 $BL)
$tbDest = New-Object Windows.Forms.TextBox
$tbDest.Location = New-Object Drawing.Point(12, 446); $tbDest.Size = New-Object Drawing.Size(616, 24); $tbDest.Anchor = $BLR
$form.Controls.Add($tbDest)
$btnBrowse = New-Btn 'Обзор…' 636 444 112 28 $BR

$cbSub = New-Object Windows.Forms.CheckBox
$cbSub.Text = 'Создать внутри папку с названием с диска'; $cbSub.Checked = $true
$cbSub.Location = New-Object Drawing.Point(12, 476); $cbSub.Size = New-Object Drawing.Size(736, 24); $cbSub.Anchor = $BLR
$form.Controls.Add($cbSub)

$btnGo     = New-Btn 'Скачать'        12  506 160 36 $BL
$btnStop   = New-Btn 'Стоп'           180 506 110 36 $BL
$btnFolder = New-Btn 'Открыть папку'  298 506 140 36 $BL
$btnGo.Font = New-Object Drawing.Font('Segoe UI', 10, [Drawing.FontStyle]::Bold)
$btnStop.Enabled = $false

$lblAll = New-Lbl '' 12 552 736 $BLR
$pbAll = New-Object Windows.Forms.ProgressBar
$pbAll.Location = New-Object Drawing.Point(12, 574); $pbAll.Size = New-Object Drawing.Size(736, 22); $pbAll.Anchor = $BLR; $pbAll.Maximum = 1000
$form.Controls.Add($pbAll)
$lblCur = New-Lbl '' 12 602 736 $BLR
$pbCur = New-Object Windows.Forms.ProgressBar
$pbCur.Location = New-Object Drawing.Point(12, 624); $pbCur.Size = New-Object Drawing.Size(736, 14); $pbCur.Anchor = $BLR; $pbCur.Maximum = 1000
$form.Controls.Add($pbCur)

$lblStatus = New-Lbl 'Вставь ссылку и нажми «Открыть».' 12 644 736 $BLR
$lblStatus.ForeColor = [Drawing.Color]::DimGray

$tbLog = New-Object Windows.Forms.TextBox
$tbLog.Multiline = $true; $tbLog.ReadOnly = $true; $tbLog.ScrollBars = 'Vertical'
$tbLog.Location = New-Object Drawing.Point(12, 666); $tbLog.Size = New-Object Drawing.Size(736, 44); $tbLog.Anchor = $BLR
$tbLog.Font = New-Object Drawing.Font('Consolas', 8.5)
$form.Controls.Add($tbLog)

# ---------------- events ----------------

$btnOpen.add_Click({ Run-Guarded { Load-Link } })
$tbLink.add_KeyDown({ param($src, $e) if ($e.KeyCode -eq 'Enter') { $e.SuppressKeyPress = $true; Run-Guarded { Load-Link } } })
$btnGo.add_Click({
    if ($tree.Nodes.Count -eq 0) { Run-Guarded { Load-Link } ; if ($tree.Nodes.Count -eq 0) { return } }
    Run-Guarded { Run-Download }
})
$btnStop.add_Click({ $S.Stop = $true; $btnStop.Enabled = $false; Set-Status 'Останавливаю…' })
$btnAll.add_Click({ Bulk { Set-Checked $tree.Nodes $true } })
$btnNone.add_Click({ Bulk { Set-Checked $tree.Nodes $false } })
$btnEven.add_Click({ Bulk { Set-Checked $tree.Nodes $true; Apply-Parity $tree.Nodes 0 } })
$btnOdd.add_Click({ Bulk { Set-Checked $tree.Nodes $true; Apply-Parity $tree.Nodes 1 } })

$tree.add_AfterCheck({
    param($src, $e)
    if ($S.Guard) { return }
    $S.Guard = $true
    try { Set-Checked $e.Node.Nodes $e.Node.Checked } finally { $S.Guard = $false }
    Update-Summary
})

$btnBrowse.add_Click({
    $d = New-Object Windows.Forms.FolderBrowserDialog
    $d.Description = 'Куда скачать файлы'
    if ($tbDest.Text -and [IO.Directory]::Exists($tbDest.Text)) { $d.SelectedPath = $tbDest.Text }
    if ($d.ShowDialog($form) -eq 'OK') { $tbDest.Text = $d.SelectedPath; Save-Settings }
})

$btnFolder.add_Click({
    $p = if ($S.LastDest -and [IO.Directory]::Exists($S.LastDest)) { $S.LastDest } else { $tbDest.Text }
    if ($p -and [IO.Directory]::Exists($p)) { Start-Process explorer.exe -ArgumentList ('"{0}"' -f $p) }
    else { [void][Windows.Forms.MessageBox]::Show('Такой папки пока нет.', 'Загрузчик') }
})

$form.add_FormClosing({
    param($src, $e)
    if ($S.Busy) {
        $a = [Windows.Forms.MessageBox]::Show('Идёт работа. Остановить и закрыть?' + "`n" + 'Недокачанное продолжится при следующем запуске.', 'Загрузчик', 'YesNo', 'Question')
        $e.Cancel = $true
        if ($a -eq 'Yes') { $S.CloseAfter = $true; $S.Stop = $true }
        return
    }
    Save-Settings
})

$form.add_Shown({
    if ($S.Pending -and $S.PendingLink) {
        $a = [Windows.Forms.MessageBox]::Show($form, ('Прошлая загрузка не закончилась:{0}{1}{0}{0}Продолжить с того же места?' -f "`n", $S.PendingLink), 'Загрузчик', 'YesNo', 'Question')
        if ($a -eq 'Yes') {
            $tbLink.Text = $S.PendingLink
            Run-Guarded { Load-Link; if (-not $S.Stop -and $tree.Nodes.Count -gt 0) { Run-Download } }
        } else {
            $S.Pending = $false; Save-Settings
        }
    }
})

Load-Settings
try { [void]$form.ShowDialog() }
catch { [void][Windows.Forms.MessageBox]::Show($_.Exception.ToString(), 'Ошибка загрузчика', 'OK', 'Error') }
