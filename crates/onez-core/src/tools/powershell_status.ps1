# 在包装命令点源用户脚本之前，于私有作用域内运行。
param($path)
$ErrorActionPreference = 'Stop'
$parseErrors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($path, [ref]$null, [ref]$parseErrors)
if ($parseErrors.Count) { throw $parseErrors[0] }

# 命名块之后不能再跟普通语句，因此把检查插进它的闭合花括号之前，
# 即使后面还有注释或嵌套块也成立。
$block = $ast.EndBlock
if (!$block) { $block = $ast.ProcessBlock }
if (!$block) { $block = $ast.BeginBlock }
if (!$block) { return }
$source = $ast.Extent.Text
$offset = if ($block.Unnamed) { $source.Length } else { $block.Extent.EndOffset - 1 }

# 在脚本内部捕获最后一条语句的状态：点源只反映调用本身的成败。
# 全新的严格模式进程可能还没跑过原生命令，LASTEXITCODE 未必存在。
$status = @'

if ($?) { exit 0 }
if (!$ExecutionContext.SessionState.PSVariable.Get('LASTEXITCODE')) { exit 1 }
# Windows PowerShell 5.1 会把重定向的原生 stderr 误判为失败。
if ($LASTEXITCODE -eq 0 -and $Error.Count -and $Error[0].FullyQualifiedErrorId -like 'NativeCommandError*') { exit 0 }
if (!$LASTEXITCODE) { exit 1 }
# 嵌套的 exit N 在 -EncodedCommand 下会被压成 1；改为让宿主刷新输出并返回原退出码。
try { $host.SetShouldExit($LASTEXITCODE) } catch { exit 1 }

'@
[IO.File]::WriteAllText($path, $source.Insert($offset, $status), [Text.Encoding]::UTF8)
