# butter shell integration for bash and zsh. It makes `butter w cd NAME`,
# and `btr w cd NAME`, change to a workspace's directory.
butter() {
    if [ "$#" -eq 3 ] && { [ "$1" = w ] || [ "$1" = workspace ]; } && [ "$2" = cd ]; then
        case "$3" in
            -*) command butter "$@"; return ;;
        esac
        local dir
        dir="$(command butter workspace path -- "$3")" || return
        builtin cd -- "$dir"
    else
        command butter "$@"
    fi
}

btr() {
    butter "$@"
}
