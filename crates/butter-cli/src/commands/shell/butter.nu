# butter shell integration for nushell. It makes `butter w cd NAME`, and
# `btr w cd NAME`, change to a workspace's directory.
# Completes butter's commands by asking butter.
def "nu-complete butter" [context: string] {
    let words = ($context | split row " " | skip 1)
    ^butter shell complete -- ...$words | lines | each {|line|
        let parts = ($line | split row "\t")
        {value: $parts.0, description: ($parts | get -o 1 | default "")}
    }
}

def --env --wrapped butter [...args: string@"nu-complete butter"] {
    let is_cd = ($args | length) == 3 and ($args.0 in [w workspace]) and $args.1 == cd
    if $is_cd and not ($args.2 | str starts-with "-") {
        let dir = (^butter workspace path -- $args.2)
        cd $dir
    } else {
        ^butter ...$args
    }
}

def --env --wrapped btr [...args: string@"nu-complete butter"] {
    butter ...$args
}
