# Installs mvq for this user. No administrator rights needed.
& {  # settings made in here do not stay in the user's window
  $ErrorActionPreference = 'Stop'
  $ProgressPreference = 'SilentlyContinue'  # makes the download fast in Windows PowerShell
  [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor 3072
  $dir = Join-Path $env:LOCALAPPDATA 'Programs\mvq'
  $exe = Join-Path $dir 'mvq.exe'
  New-Item -ItemType Directory -Force $dir | Out-Null
  $base = 'https://github.com/Boughzala-ayoub/mvq/releases/latest/download/mvq-windows-x64.exe'
  Invoke-WebRequest -UseBasicParsing $base -OutFile "$exe.new"
  $want = ((Invoke-WebRequest -UseBasicParsing "$base.sha256").Content | ForEach-Object { if ($_ -is [byte]) { [char]$_ } else { $_ } }) -join ''
  if ((Get-FileHash "$exe.new" -Algorithm SHA256).Hash -ne $want.Trim().Split(' ')[0]) { throw 'The download is damaged. Please run the command again.' }
  Move-Item -Force "$exe.new" $exe
  # Entries like %USERPROFILE%\bin in the user's PATH stay as they are.
  $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
  $path = $key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
  if (";$path;" -notlike "*;$dir;*") {
    $key.SetValue('Path', ((@($path.TrimEnd(';'), $dir) | Where-Object { $_ }) -join ';'), 'ExpandString')
    [Environment]::SetEnvironmentVariable('MVQ_INSTALL', $null, 'User')  # tells open programs that the PATH changed
  }
  if (";$env:Path;" -notlike "*;$dir;*") { $env:Path += ";$dir" }
  & $exe :help
  "`nInstalled. In a Maven project, run mvq where you would run mvn."
}
