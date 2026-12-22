#!/bin/sh
set -eu
HERE=${0%/*}
if [ -f "$HERE/constant-email" ]; then
    printf '%s\n' '{"ownedBy":{"email":"actual@example.test"}}'
    exit 0
fi
counter=$HERE/count
n=1
if [ -f "$counter" ]; then
    read -r previous < "$counter"
    n=$((previous + 1))
fi
printf '%s\n' "$n" > "$counter"
case " $* " in
    *" info "*)
        if [ "$n" -eq 1 ]; then
            printf '%s\n' '{"ownedBy":{"email":"a@example.test"}}'
        elif [ "$n" -eq 2 ]; then
            printf '%s\n' '{}'
        elif [ "$n" -lt 5 ]; then
            printf '%s\n' 'fatal' >&2
            exit 1
        else
            printf '%s\n' '{"ownedBy":{"email":"b@example.test"}}'
        fi
        ;;
    *" list "*)
        if [ "$n" -eq 4 ]; then
            printf '%s\n' 'fatal' >&2
            exit 1
        fi
        printf '%s\n' '[]'
        ;;
esac
