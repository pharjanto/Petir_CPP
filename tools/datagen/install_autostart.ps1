# Creates the "Petir datagen" task: start.bat auto, 2 minutes after startup,
# no time limit, whether or not the user is logged on.
$credential = Get-Credential -UserName "$env:USERDOMAIN\$env:USERNAME" -Message "Your Windows sign-in password, so the task can run before you log in"
if (-not $credential) { Write-Host "Cancelled."; exit 1 }
$action = New-ScheduledTaskAction -Execute (Join-Path $PSScriptRoot "start.bat") -Argument "auto"
$trigger = New-ScheduledTaskTrigger -AtStartup
$trigger.Delay = "PT2M"
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable
Register-ScheduledTask -TaskName "Petir datagen" -Action $action -Trigger $trigger -Settings $settings -User $credential.UserName -Password $credential.GetNetworkCredential().Password -RunLevel Limited -Force | Out-Null
Write-Host "Task 'Petir datagen' created. remove_autostart.bat deletes it."
