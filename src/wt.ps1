# Splits the Windows Terminal tab whose title shows __MARK__, once it is the tab in front.
[Console]::OutputEncoding = New-Object Text.UTF8Encoding $false
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$A = [Windows.Automation.AutomationElement]
$T = [Windows.Automation.TreeScope]
$isWindow = New-Object Windows.Automation.PropertyCondition($A::ClassNameProperty, 'CASCADIA_HOSTING_WINDOW_CLASS')
$isTab = New-Object Windows.Automation.PropertyCondition($A::ControlTypeProperty, [Windows.Automation.ControlType]::TabItem)

function Windows { $A::RootElement.FindAll($T::Children, $isWindow) }
function Tabs {
    foreach ($w in Windows) {
        foreach ($t in $w.FindAll($T::Descendants, $isTab)) {
            @{ Tab = $t; Window = $w; Id = $t.GetRuntimeId() -join '.'; Name = $t.Current.Name }
        }
    }
}
# wt.exe splits in the window used last, which with several has to be the one with the keyboard.
function HasKeyboard($window) {
    $e = $A::FocusedElement
    while ($e) {
        if ($A::Equals($e, $window)) { return $true }
        $e = [Windows.Automation.TreeWalker]::ControlViewWalker.GetParent($e)
    }
    $false
}

$before = @{}
Tabs | ForEach-Object { $before[$_.Id] = $_.Name }
'ready'
$hit = $null
$giveUp = (Get-Date).AddSeconds(2)
while (-not $hit -and (Get-Date) -lt $giveUp) {
    $hit = Tabs | Where-Object { $_.Name.Contains('__MARK__') } | Select-Object -First 1
    if (-not $hit) { Start-Sleep -Milliseconds 50 }
}
if (-not $hit) { 'none'; exit }
"found $($before[$hit.Id])"

$selection = $hit.Tab.GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern)
# Reading a closed tab throws, which ends the wait.
$ErrorActionPreference = 'Stop'
while (-not ($selection.Current.IsSelected -and (@(Windows).Count -eq 1 -or (HasKeyboard $hit.Window)))) {
    Start-Sleep -Milliseconds 400
}
& wt.exe @(__ARGS__)
'split'
