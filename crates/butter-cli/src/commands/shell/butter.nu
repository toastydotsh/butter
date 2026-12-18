# butter shell integration for nushell. It makes `butter w cd NAME`, and
# `btr w cd NAME`, change to a workspace's directory.
# Completes butter's commands by asking butter. With nothing to offer, it
# returns nothing, so nushell completes file names instead.
def "nu-complete butter" [context: string] {
    let words = ($context | split row " " | skip 1)
    let found = (^butter shell complete -- ...$words | lines | each {|line|
        let parts = ($line | split row "\t")
        let description = if ($parts | length) > 1 { $parts | last } else { "" }
        {value: ($parts | first), description: $description}
    })
    if ($found | is-empty) { null } else { $found }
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
