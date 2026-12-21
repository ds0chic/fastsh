#requires -Version 7.0
param([Parameter(Mandatory)][string]$Fastsh,[Parameter(Mandatory)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$Sha256,[Parameter(Mandatory)][ValidateSet('175','177')][string]$Scope)
$ErrorActionPreference='Stop'
$exe=(Resolve-Path -LiteralPath $Fastsh).Path
if ((Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash -ne $Sha256){throw 'Unexpected fastsh image'}
$roots=@((Join-Path $env:ProgramFiles 'Git'),(Join-Path $env:LOCALAPPDATA 'Programs\Git'))
$gitRoot=$roots | Where-Object {[IO.File]::Exists((Join-Path $_ 'usr\bin\printf.exe')) -and [IO.File]::Exists((Join-Path $_ 'bin\bash.exe'))} | Select-Object -First 1
if(!$gitRoot){throw 'No standard Git for Windows installation; live matrix not run'}
$bin=Join-Path $gitRoot 'bin\bash.exe'; $usr=Join-Path $gitRoot 'usr\bin\bash.exe'; $fmt=Join-Path $gitRoot 'usr\bin\printf.exe'; $gd=Join-Path $gitRoot 'cmd'; $sys=Join-Path $env:SystemRoot 'System32'
foreach($one in @($bin,$usr,$fmt,(Join-Path $gitRoot 'usr\bin\msys-2.0.dll'),(Join-Path $gd 'git.exe'))){if(![IO.File]::Exists($one)){throw 'Missing Git target'}}
$base=[IO.Path]::GetFullPath([IO.Path]::GetTempPath()); $leaf='dot-fastsh-argv-'+[Guid]::NewGuid().ToString('N'); $tmp=Join-Path $base $leaf; if([IO.Directory]::Exists($tmp)){throw 'Conflicting directory'}; [void][IO.Directory]::CreateDirectory($tmp)
function Run-One($n,$image,[string[]]$argv,$paths,$expect,$extensions='.EXE;.COM'){
$p=[Diagnostics.ProcessStartInfo]::new()
$p.FileName=$image; $p.UseShellExecute=$false; $p.CreateNoWindow=$true; $p.WorkingDirectory=$tmp; $p.RedirectStandardOutput=$true; $p.RedirectStandardError=$true; $p.Environment.Clear()
foreach($k in @('TEMP','TMP','USERPROFILE','HOME','APPDATA','LOCALAPPDATA','XDG_CACHE_HOME','XDG_CONFIG_HOME','XDG_STATE_HOME')){$p.Environment[$k]=$tmp}
$p.Environment['SystemRoot']=$env:SystemRoot; $p.Environment['WINDIR']=$env:SystemRoot; $p.Environment['PATH']=$paths; if($null -ne $extensions){$p.Environment['PATHEXT']=$extensions}; $p.Environment['FASTSH_NO_METRICS']='1'; $p.Environment['FASTSH_METRICS_PATH']=Join-Path $tmp 'metrics.jsonl'; $p.Environment['GIT_CONFIG_NOSYSTEM']='1'; $p.Environment['LC_ALL']='C.UTF-8'; $p.StandardOutputEncoding=[Text.Encoding]::UTF8; $p.StandardErrorEncoding=[Text.Encoding]::UTF8
foreach($arg in $argv){$p.ArgumentList.Add($arg)}
$a=[Diagnostics.Process]::Start($p); $s=$a.StandardOutput.ReadToEndAsync(); $e=$a.StandardError.ReadToEndAsync()
if(!$a.WaitForExit(20000)){try{$a.Kill($true)}catch{};throw 'Timeout'}
$o=$s.Result; $err=$e.Result; $ec=$a.ExitCode; $a.Dispose()
[pscustomobject]@{case=$n; exit=$ec; expected=$expect.Length; received=$o.Length; exact=($o -ceq $expect); stdout=$o.Substring(0,[Math]::Min(2048,$o.Length)); stderr=$err.Substring(0,[Math]::Min(1000,$err.Length))}
}
function Case($r,$ok,$kind){
    $r | Add-Member -NotePropertyName assertion -NotePropertyValue $kind
    $r | Add-Member -NotePropertyName pass -NotePropertyValue ([bool]$ok)
    $r | ConvertTo-Json -Compress
    if(!$ok){$script:fails++}
}
$fails=0
try {
    $bp=$bin.Replace('\','/'); $up=$usr.Replace('\','/'); $fp=$fmt.Replace('\','/'); $word='a\\b c'
    $trusted=(Split-Path $bin)+';'+$gd+';'+$sys
    $r=Run-One 'direct_bash_control' $bin @('--noprofile','--norc','-c','printf OK') $trusted 'OK'
    Case $r ($r.exit -eq 0 -and $r.exact) 'reference'
    if($Scope -eq '175'){
        foreach($value in @('Alpha Beta',$word,'a\b c','plain','','蓝 猫','tail\','with space\')){
            $r=Run-One ('printf_'+$value.Length) $exe @('run',("'"+$fp+"' '[%s][%s]' '"+$value+"' sentinel")) $trusted ("["+$value+"][sentinel]")
            Case $r ($r.exit -eq 0 -and $r.exact) 'argument exactly matches'
        }
        foreach($sh in @($bp,$up)){
            $long=(' '*9000)+'printf OK'
            $r=Run-One 'long_quoted_script' $exe @('run',("'"+$sh+"' --noprofile --norc -c '"+$long+"'")) $trusted 'OK'
            Case $r ($r.exit -ne 0 -and $r.received -eq 0 -and $r.stderr -match 'Git for Windows limit') 'explicit size refusal, nothing executed'
        }
        $cmd=Join-Path $sys 'cmd.exe'
        if(![IO.File]::Exists($cmd)){throw 'cmd control absent'}
        $cmdpath=$cmd.Replace('\','/')
        $r=Run-One 'native_cmd_control' $exe @('run',("'"+$cmdpath+"' /d /c 'echo Alpha Beta'")) $trusted "Alpha Beta`r`n"
        Case $r ($r.exit -eq 0 -and $r.stdout.TrimEnd() -ceq 'Alpha Beta') 'existing native cmd behavior'
    }else{
        $r=Run-One 'bare_bash_on_PATH' $exe @('run',"bash --noprofile --norc -c 'printf OK'") $trusted 'OK'
        Case $r ($r.exit -eq 0 -and $r.exact) 'PATH winner'
        if([IO.File]::Exists((Join-Path $gd 'bash.exe'))){throw 'fixture PATH contains bash'}
        foreach($name in @('bash','bash.exe')){
            $r=Run-One 'bare_bash_git_cmd_only' $exe @('run',("$name --noprofile --norc -c 'printf OK'")) $gd 'OK'
            Case $r ($r.exit -eq 0 -and $r.exact) 'installed fallback'
        }
        $r=Run-One 'explicit_bash_source' $exe @('run',("'"+$bp+"' --noprofile --norc -c 'printf OK'")) $gd 'OK'
        Case $r ($r.exit -eq 0 -and $r.exact) 'explicit path'

        function Check-Which($name,$command,$dirs,$ext,$wanted) {
            $r=Run-One $name $exe @('run',$command) $dirs '' $ext
            $lines=@(($r.stdout -split '\r?\n') | Where-Object {$_ -ne ''} | ForEach-Object {$_.Replace('\','/').ToLowerInvariant()})
            $ok=($r.exit -eq 0 -and ($lines -join '|') -ceq ($wanted -join '|').ToLowerInvariant())
            Case $r $ok 'which selects exact Git executable(s) in expected order'
        }
        foreach($ext in @('.EXE', '', $null)){
            Check-Which 'which_bash_fallback' 'which bash' $gd $ext @($bp)
            Check-Which 'which_all_bash_fallback' 'which -a bash' $gd $ext @($bp)
        }
        foreach($command in @('which bash','which -a bash',"bash --noprofile --norc -c 'printf OK'")){
            $r=Run-One 'cmd_only_ext_excludes_bare_bash' $exe @('run',$command) $gd '' '.CMD'
            Case $r ($r.exit -ne 0 -and $r.received -eq 0) 'no implicit exe discovery with PATHEXT=.CMD'
        }
        Check-Which 'explicit_exe_ignores_pathext' 'which bash.exe' $gd '.CMD' @($bp)
        $r=Run-One 'explicit_exe_run_ignores_pathext' $exe @('run',"bash.exe --noprofile --norc -c 'printf OK'") $gd 'OK' '.CMD'
        Case $r ($r.exit -eq 0 -and $r.exact) 'explicit exe runs with CMD-only PATHEXT'
        $uFirst=(Split-Path $usr)+';'+(Split-Path $bin)
        Check-Which 'which_honors_PATH' 'which bash' $uFirst '.EXE' @($up)
        Check-Which 'which_all_preserves_PATH_order' 'which -a bash' $uFirst '.EXE' @($up,$bp)

        $r=Run-One 'explicit_missing_bash' $exe @('run',"'./absent/bash.exe' --noprofile --norc -c 'printf OK'") $gd 'OK'
        Case $r ($r.exit -ne 0 -and $r.received -eq 0) 'explicit path cannot fallback'
    }
}

finally {
$count=[IO.Directory]::GetFileSystemEntries($tmp).Count
if($count -eq 0 -and [IO.Path]::GetFileName($tmp) -ceq $leaf -and [IO.Path]::GetDirectoryName($tmp).TrimEnd('\') -ieq $base.TrimEnd('\')){[IO.Directory]::Delete($tmp,$false)}
[pscustomobject]@{scratch_entries=$count;scratch_removed=(-not [IO.Directory]::Exists($tmp))}|ConvertTo-Json -Compress
}
if($fails -gt 0){throw "$fails acceptance check(s) failed"}
