# The Waits are the demo's checks: no gif unless omq does what it shows.
Output "/tmp/demo.gif"

Set Shell bash
Set FontSize 20
Set Width 1440
Set Height 380
Set Padding 24
Set Framerate 15
Set TypingSpeed 40ms
Set Theme "Catppuccin Mocha"

Hide
Type "PS1='$ '; clear"
Enter
Sleep 500ms
Show

Type "omq submit --label backup -- ./backup.sh"
Enter
Wait+Screen@10s /accepted/
Sleep 1500ms
Type "omq ls"
Enter
Wait+Screen@10s /"backup"  COMMAND_SUCCEEDED/
Sleep 1500ms
Type "omq logs $(omq ls | cut -d' ' -f1)"
Enter
Wait+Screen@10s /12 photos/
Sleep 1500ms
Type "omq schedule-add --label nightly --cron '30 2 * * *' -- ./backup.sh"
Enter
Wait+Screen@10s /scheduled/
Sleep 1s
Type "omq schedules"
Enter
Wait+Screen@10s /"nightly"  30 2/
Sleep 4s
