#!/bin/sh
# agentflow guard: a worker branch may enter an ordinary branch only after `agentflow run` passed on its commit.
[ "$1" = prepared ] || exit 0
project=@PROJECT@
agentflow=@AGENTFLOW@

while read -r _ new ref; do
    case $ref in
        refs/heads/agentflow/*) continue ;;
        refs/heads/*) ;;
        *) continue ;;
    esac
    case $new in
        *[!0]*) ;;
        *) continue ;;
    esac
    old=$(git rev-parse --verify --quiet "$ref")
    for tip in $(git for-each-ref --format='%(objectname)' --merged "$new" ${old:+--no-merged "$old"} refs/heads/agentflow/ | sort -u); do
        # A worker without commits still points at history another branch already has.
        git for-each-ref --contains "$tip" --format='%(refname)' refs/heads refs/remotes | grep -qv /agentflow/ && continue
        (
            unset $(git rev-parse --local-env-vars)
            cd "$project" && "$agentflow" evidence verify --revision "$tip" >/dev/null
        ) || {
            echo "agentflow guard: refused to move $ref. Validate the worker commit with 'agentflow run' first." >&2
            exit 1
        }
    done
done
