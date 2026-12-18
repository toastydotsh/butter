# butter shell integration for fish. It makes `butter w cd NAME`, and
# `btr w cd NAME`, change to a workspace's directory.
function butter --wraps butter
    if test (count $argv) -eq 3; and contains -- $argv[1] w workspace; and test $argv[2] = cd; and not string match -q -- '-*' $argv[3]
        set -l dir (command butter workspace path -- $argv[3]); or return
        builtin cd -- $dir
    else
        command butter $argv
    end
end

function btr --wraps butter
    butter $argv
end
