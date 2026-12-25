# From a project without CI to a pipeline, and turning a rule off again
Output docs/demo/update.gif
Source docs/demo/common.tape

Type "ls" Enter
Sleep 1.5s
Type "cibox update" Enter
Sleep 3s
Type "clear; head -n 28 .github/workflows/ci.yml" Enter
Sleep 5s
Type "clear; echo '(rust_audit: (enabled: false))' > cibox.ron" Enter
Sleep 1s
Type "cibox update" Enter
Sleep 4s
