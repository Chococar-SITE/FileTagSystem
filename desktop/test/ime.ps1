# Tries the input method that comes with Windows (Microsoft Bopomofo) in the
# search field. For the pictures only: whether a runner can have one is not
# the program's fault, so nothing here fails the test. Uses the functions and
# the open window of window.ps1.
try {
  "--- input method: $((Get-WinUserLanguageList | ForEach-Object { "$($_.LanguageTag) [$($_.InputMethodTips -join ' ')]" }) -join ', ')"
  "ctfmon: $((Get-Process ctfmon -ErrorAction SilentlyContinue).Id -join ' ')"
  Click 150 24
  Key 0x23 0x4F # End
  foreach ($i in 1..8) { Key 0x08 0x0E }
  $h = $script:p.MainWindowHandle
  "keyboard layout of the window before: $('{0:X}' -f [Win]::Layout($h))"
  [Win]::Ask($h, '00000404')
  Start-Sleep 2
  "and after asking for Chinese (Taiwan): $('{0:X}' -f [Win]::Layout($h))"
  Shot 'ime-before'
  # The keys 5 J / for the sounds, as on every keyboard in Taiwan.
  Key 0x35 0x06; Key 0x4A 0x24; Key 0xBF 0x35
  Start-Sleep 1; Shot 'ime-composing'
  Key 0x20 0x39 # first tone
  Start-Sleep 1; Shot 'ime-tone'
  Key 0x28 0x50 # Down: the list of candidates
  Start-Sleep 2; Shot 'ime-candidates'
  Key 0x0D 0x1C; Key 0x0D 0x1C
  Start-Sleep 1; Shot 'ime-done'
} catch { "input method not tried to the end: $_" }
