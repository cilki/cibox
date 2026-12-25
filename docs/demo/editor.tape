# Toggling rules in the editor, with the preview of what changes
Output docs/demo/editor.gif
Source docs/demo/common.tape

Hide
Type "cibox update > /dev/null; clear" Enter
Sleep 1s
Show

Type "cibox" Enter
Sleep 2s
Down@500ms 2
Sleep 500ms
# Turn a rule off: its job shows up as removed
Space
Sleep 3s
# Test on two toolchains
Up@500ms 2
Right
Sleep 1.5s
Down
Sleep 500ms
Enter
Sleep 500ms
Type "stable"
Sleep 500ms
Enter
Sleep 1s
Down
Sleep 500ms
Enter
Sleep 500ms
Type "nightly"
Sleep 500ms
Enter
Sleep 3s
Type "q"
Sleep 500ms
Type "cat cibox.ron" Enter
Sleep 3s
