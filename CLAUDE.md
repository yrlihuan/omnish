## Basic rules
DO NOT run omnish-daemon via bash tool, ask me to do it.
Integration tests are under tools/integration_tests. To understand how integration test works, read lib.sh and test_basic.sh.
DO NOT run integration tests on the development machine; they only run in GitLab CI. They talk to the live daemon and edit its daemon.toml and threads (the post-test thread cleanup has soft-deleted real conversations). To check a change, push it and read the CI job log.
Write commit messages in english.
ALWAYS do release build.
Commit directly on the master branch; do not create feature branches.
NEVER use em-dash (`—`, U+2014) anywhere - not in code, comments, strings, prompts, or docs. Use ASCII hyphen `-` instead. Em-dash renders unreliably across terminals (e.g. ConEmu) and has no functional benefit.

## Useful glab comments:

### view issue with comments
glab api projects/dev%2Fomnish/issues/<id>/notes

### add comment for issue
glab issue note <id> -m "评论内容"

### close issue
glab issue close <id>

### notes
when viewing issue, read both title and comments.
when closing issue, push (to get correct commit id) and append commits info.

## Index of implementation docs
@docs/implementation/index.md
