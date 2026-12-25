# Settings shared by the demos, and a small Rust project for them to run in.
# Record a demo from the root of the repository, with cibox on PATH:
#
#     vhs docs/demo/update.tape
Require cibox
Require git

Set Shell bash
Set FontSize 18
Set Width 1200
Set Height 720
Set Padding 20
Set TypingSpeed 60ms

Hide
Type "cd $(mktemp -d) && git init -q . && git remote add origin https://github.com/example/app.git" Enter
Type "mkdir src && echo 'fn main() {}' > src/main.rs && echo 'FROM scratch' > Dockerfile" Enter
Type `printf '[package]\nname = "app"\nversion = "0.1.0"\n' > Cargo.toml` Enter
Type "clear" Enter
Sleep 500ms
Show
