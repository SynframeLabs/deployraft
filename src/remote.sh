# Runs on the server in /bin/sh. remote_command() in main.rs puts the values from the
# configuration before this file and removes the comments.
#
# Every variable starts with dr_, because assigning a variable that the server exports
# would change it for the deployment command too.
#
# The record of a deployment is a directory named
# <number>-<start in Unix seconds>-<process number>:
#   log                  everything the command printed
#   process              the process that runs the command, until the result is known:
#                        <process number> <identity>
#                        <app>/<name of the record>
#   scheduled            instead of process while a job waits for its time: the answer of at
#   finished-<number>-<exit status>-<end in Unix seconds>-<commit>
#   interrupted-<number>
#   ignored              next to interrupted, when a new deployment was allowed after it
#   late-<number>        next to scheduled, when the time of the job has passed
#   not-started-<reason>
# The numbers give the order in which deployments started and ended. The clock does not,
# because it can be set back. An interrupted deployment and a job that does not start on time
# cannot save anything, so they get their number from the next one that starts or ends.
# A result is saved by renaming process, because that needs no space on a full disk and
# nobody can see it half done.

dr_state_directory=$HOME/.local/state/deployraft
dr_records=$dr_state_directory/deployments/$dr_app

dr_refuse() {
    echo "deployraft: refused $1" >&2
    exit 1
}

# Sets dr_identity, which no other process has, also when it gets the same number later or
# after a restart of the server.
dr_identify() {
    { read -r dr_stat <"/proc/$1/stat" && read -r dr_boot </proc/sys/kernel/random/boot_id; } 2>/dev/null ||
        return 1

    # The process name in brackets can contain spaces. After it the first field is the state
    # and the 20th the start time.
    # shellcheck disable=SC2086
    set -- ${dr_stat##*) }

    case $1 in
        Z | X) return 1 ;;
    esac

    dr_identity=$dr_boot-${20}
}

dr_alive() {
    dr_identify "$1" && [ "$dr_identity" = "$2" ]
}

# Sets dr_number to the next number, after giving one to each interrupted deployment and late
# job. All of them have the same length, so that the names of the records sort by it.
dr_count() {
    dr_number=1000000

    for dr_file in "$dr_records"/[0-9]* "$dr_records"/[0-9]*/finished-*; do
        dr_name=${dr_file##*/}
        dr_name=${dr_name#finished-}
        dr_name=${dr_name%%-*}

        case $dr_name in
            *[!0-9]*) ;;
            *) [ "$dr_name" -le "$dr_number" ] || dr_number=$dr_name ;;
        esac
    done

    dr_number=$((dr_number + 1))

    for dr_file in "$dr_records"/[0-9]*/process "$dr_records"/[0-9]*/scheduled; do
        dr_unnumbered=${dr_file%/*}
        dr_inspect "$dr_unnumbered"

        case $dr_state-$dr_order in
            interrupted-9999999) mv "$dr_unnumbered/process" "$dr_unnumbered/interrupted-$dr_number" ;;
            overdue-9999999) mkdir "$dr_unnumbered/late-$dr_number" ;;
            *) false ;;
        esac 2>/dev/null && dr_number=$((dr_number + 1))
    done
}

# Takes the lock of the group and the one of the app. Otherwise sets dr_denied to the reason:
# record, hardlink, or busy-<start>-<app> and interrupted-<start>-<app> with the deployment that is
# in the way.
# A deployment that is only being scheduled takes no lock, its job does it when it starts.
# The group comes first, so that a refusal does not name an app that is about to be refused too.
dr_lock() {
    for dr_key in ${dr_group:+"group-$dr_group"} "app-$dr_app"; do
        dr_take "$dr_state_directory/locks/$dr_key" || return 1
    done
}

# A lock is a directory with numbered files. The highest number belongs to the last deployment
# that took the lock, and the file is its process file. The lock is free when that process has
# ended, so nothing has to release it, also after a restart of the server.
# shortcut: without hard links in the home directory every deployment is refused, take the number
# in another way when such a server has to be supported.
dr_take() {
    dr_failed=
    dr_denied=record
    (umask 077 && mkdir -p "$1") 2>/dev/null || return 1

    while :; do
        dr_last=1000000

        for dr_file in "$1"/[0-9]*; do
            [ ! -e "$dr_file" ] || dr_last=${dr_file##*/}
        done

        # Nobody else has the number that could not be taken, so it is not possible here at all.
        if [ "$dr_last" = "$dr_failed" ]; then
            dr_denied=hardlink
            return 1
        fi

        dr_check "$1/$dr_last"

        case $dr_holder in
            busy)
                [ -z "$dr_scheduling" ] || return 0
                dr_denied=busy-$dr_requested-$dr_holder_app
                return 1
                ;;
            interrupted)
                if [ -z "$dr_ignore_interrupted" ]; then
                    dr_denied=interrupted-$dr_requested-$dr_holder_app
                    return 1
                fi

                mkdir "$dr_holder_record/ignored" 2>/dev/null || [ -e "$dr_holder_record/ignored" ] || return 1
                ;;
        esac

        [ -z "$dr_scheduling" ] || return 0
        dr_taken=$1/$((dr_last + 1))

        # Of several deployments that start at the same moment, ln lets only one take the number,
        # and the file has its content from the start.
        if ln "$dr_new/process" "$dr_taken" 2>/dev/null; then
            for dr_file in "$1"/[0-9]*; do :; done

            # The highest file is never removed. When it is another one, the lock was taken and
            # the lower files were removed after the look for the last number.
            if [ "$dr_file" = "$dr_taken" ]; then
                break
            fi

            rm -f "$dr_taken"
        else
            dr_failed=$dr_last
        fi
    done

    for dr_file in "$1"/[0-9]*; do
        [ "$dr_file" = "$dr_taken" ] || rm -f "$dr_file"
    done
}

# Sets dr_holder to busy or interrupted when the deployment that took the lock with this file is
# in the way of another one, with dr_holder_app, dr_holder_record and dr_requested, its start.
dr_check() {
    dr_holder=
    { { read -r dr_pid dr_saved && read -r dr_name; } <"$1"; } 2>/dev/null || return 0
    dr_holder_app=${dr_name%%/*}
    dr_holder_record=$dr_state_directory/deployments/$dr_name

    # This comes before looking for the result, because the result is saved before the end.
    if dr_alive "$dr_pid" "$dr_saved"; then
        dr_holder=busy
    fi

    dr_inspect "$dr_holder_record"

    case $dr_state in
        finished | not-started) dr_holder= ;;
        interrupted)
            # A deployment that has no record yet has not started its command.
            if [ -z "$dr_holder" ] && [ -e "$dr_holder_record" ] && [ ! -e "$dr_holder_record/ignored" ]; then
                dr_holder=interrupted
            fi
            ;;
    esac
}

# Creates the record under a temporary name, so that an unfinished one is never read.
dr_create() {
    dr_count
    dr_id=$dr_number-$(date +%s)-$$
    dr_record=$dr_records/$dr_id
    dr_new=$dr_records/.new-$dr_id

    dr_identify $$ || dr_refuse system

    dr_denied=record

    # Only the record is private. The command has to keep the umask of the account.
    if (
        umask 077
        mkdir -p "$dr_records" && mkdir "$dr_new" && : >"$dr_new/log" || exit 1

        if [ -n "$dr_scheduling" ]; then
            : >"$dr_new/scheduled"
        else
            printf "%s\n" "$$ $dr_identity" "$dr_app/$dr_id" >"$dr_new/process"
        fi
    ) 2>/dev/null && dr_lock && mv "$dr_new" "$dr_record" 2>/dev/null; then
        return
    fi

    rm -rf "$dr_new"
    dr_refuse "$dr_denied $(date +%s)"
}

dr_run() {
    # Without this a power failure in the first half a minute can leave an empty lock file, and
    # the next deployment would not know about this one. The lock is the same file as process.
    # An older sync ignores the names and saves everything.
    sync "$dr_record/process" "$dr_record" "$dr_records" 2>/dev/null

    # The group hides what this shell says itself: older bash prints the whole command, which
    # may contain secrets, when a signal kills it.
    { /bin/sh -c "$dr_command" </dev/null >>"$dr_record/log" 2>&1 3<&-; } 2>/dev/null
    dr_exit=$?
}

dr_save() {
    dr_commit=$( (cd -- "$dr_directory" && git rev-parse --verify HEAD) 2>/dev/null)
    dr_count
    mv "$dr_record/process" "$dr_record/finished-$dr_number-$dr_exit-$(date +%s)-$dr_commit"

    # Keeps the last 50 records.
    set -- "$dr_records"/[0-9]*

    while [ $# -gt 50 ]; do
        dr_inspect "$1"

        case $dr_state in
            running | scheduled | overdue) ;;
            *) rm -rf "$1" ;;
        esac

        shift
    done
}

# Copies the log to the connection while the command runs. It ends on its own only after this
# shell was killed. Otherwise its number could belong to another process when it is stopped.
dr_follow() {
    trap "exit" TERM
    dr_identify $$
    dr_self=$dr_identity

    while dr_alive $$ "$dr_self"; do
        cat <&3 2>/dev/null
        sleep 1 >/dev/null 2>&1 3<&- &
        wait $!
    done

    cat <&3
    echo "deployraft: interrupted" >&2
}

# Sets dr_state and the details of a record.
dr_inspect() {
    dr_state=interrupted
    # Without a number it was interrupted or late after everything that has one.
    dr_order=9999999
    dr_requested=${1##*/}
    dr_created=${dr_requested%%-*}
    dr_requested=${dr_requested#*-}
    dr_requested=${dr_requested%-*}
    dr_result=
    dr_finished=
    dr_revision=
    dr_reason=
    dr_time=

    # shortcut: only the shell that waits for the command is checked, so a command that
    # outlives it counts as interrupted, check its whole process group when that happens.
    # This comes before looking for the result, because the result is saved before the end.
    if { read -r dr_pid dr_saved <"$1/process"; } 2>/dev/null && dr_alive "$dr_pid" "$dr_saved"; then
        dr_state=running
    fi

    for dr_file in "$1"/finished-* "$1"/interrupted-* "$1"/not-started-*; do
        dr_name=${dr_file##*/}

        case $dr_name in
            *"*") ;;
            finished-*)
                dr_state=finished
                dr_name=${dr_name#finished-}
                dr_order=${dr_name%%-*}
                dr_name=${dr_name#*-}
                dr_result=${dr_name%%-*}
                dr_name=${dr_name#*-}
                dr_finished=${dr_name%%-*}
                dr_revision=${dr_name#*-}
                ;;
            interrupted-*)
                dr_order=${dr_name#interrupted-}
                ;;
            *)
                dr_state=not-started
                dr_order=$dr_created
                dr_reason=${dr_name#not-started-}
                ;;
        esac
    done

    if [ -e "$1/scheduled" ]; then
        dr_state=scheduled
        dr_order=$dr_created
        dr_time=$(sed -n "s/^job \([0-9]*\) at /\1 /p" "$1/scheduled" 2>/dev/null)
        dr_job=${dr_time%% *}
        dr_time=${dr_time#* }

        # A job starts within a day. BusyBox cannot read the date that at prints.
        dr_due=$(date -d "${dr_time:-unknown}" +%s 2>/dev/null) || dr_due=$((dr_requested + 90000))

        # shortcut: without the number a job that left the queue counts as waiting for up to 25
        # hours, read it in another way when a server with a different at has to be supported.
        if [ -n "$dr_job" ] && dr_queue=$(atq 2>/dev/null) &&
            ! printf "%s\n" "$dr_queue" | grep "^${dr_job}[^0-9]" >/dev/null; then
            dr_state=not-started
            dr_reason=queue
        elif [ "$(date +%s)" -gt $((dr_due + 300)) ]; then
            dr_state=overdue
            dr_reason=${dr_time:-an unknown time}
            dr_order=9999999

            for dr_file in "$1"/late-[0-9]*; do
                [ ! -e "$dr_file" ] || dr_order=${dr_file##*-}
            done
        fi
    fi
}

# Finds the deployment to show: the one that is running, otherwise the one that ended last. It
# does not have to be the one that started last, because two can overlap. Sets dr_next to the
# time of the first waiting job, and dr_blocked to the time of the last job that did not start
# because another deployment was running, with the reason in dr_blocked_by. Not when a newer
# job already waits instead of it.
dr_find() {
    dr_shown=
    dr_shown_state=
    dr_shown_order=0
    dr_next=
    dr_next_state=
    dr_blocked=
    dr_blocked_by=
    dr_blocked_order=0
    set -- "$dr_records"/[0-9]*

    # Nothing has matched. A missing file is not enough, because a job that starts gives its
    # record a new name.
    if [ "$1" = "$dr_records/[0-9]*" ]; then
        return
    fi

    for dr_candidate; do
        dr_inspect "$dr_candidate"

        if [ ! -e "$dr_candidate" ]; then
            dr_find
            return
        fi

        case $dr_action-$dr_state in
            status-scheduled | status-overdue)
                if [ -n "$dr_time" ] && { [ -z "$dr_next" ] || [ "$dr_due" -lt "$dr_next_due" ]; }; then
                    dr_next=$dr_time
                    dr_next_due=$dr_due
                    dr_next_state=$dr_state
                fi

                [ "$dr_state" = overdue ] || dr_blocked_by=
                ;;
            status-not-started)
                dr_blocked=$dr_requested
                dr_blocked_by=$dr_reason
                dr_blocked_order=$dr_order
                ;;
            logs-scheduled | logs-overdue | logs-not-started) continue ;;
        esac

        if [ "$dr_state" = running ] ||
            { [ "$dr_shown_state" != running ] && [ "$dr_order" -ge "$dr_shown_order" ]; }; then
            dr_shown=$dr_candidate
            dr_shown_state=$dr_state
            dr_shown_order=$dr_order
        fi
    done
}

dr_print() {
    if [ -n "$2" ]; then
        echo "deployraft: $1 $2"
    fi
}

dr_print_time() {
    if [ -n "$2" ]; then
        dr_print "$1" "$2 $(date -d "@$2" "+%Y-%m-%d %H:%M:%S %Z" 2>/dev/null || echo "$2 (Unix seconds)")"
    fi
}

dr_scheduling=$dr_at

if [ -n "$dr_pending" ]; then
    # The job of at. It does not run the command when it cannot take over its record, or when
    # another deployment is in the way. An interruption that was ignored when the job was
    # scheduled is marked, a later one stops the job.
    dr_scheduling=
    dr_ignore_interrupted=
    dr_new=$dr_records/$dr_pending
    dr_count
    dr_id=$dr_number-$(date +%s)-$$
    dr_record=$dr_records/$dr_id
    dr_denied=record

    if ! {
        dr_identify $$ &&
            (umask 077 && printf "%s\n" "$$ $dr_identity" "$dr_app/$dr_id" >"$dr_new/process") &&
            dr_lock &&
            mv "$dr_new" "$dr_record" &&
            rm "$dr_record/scheduled"
    }; then
        mv "$dr_new/scheduled" "$dr_new/not-started-$dr_denied"
        mv "$dr_new" "$dr_record"
        exit 1
    fi

    if cd -- "$dr_directory" 2>>"$dr_record/log"; then
        dr_run
        dr_save
    else
        mv "$dr_record/process" "$dr_record/not-started-directory"
    fi

    exit
fi

if [ "$dr_action" != deploy ]; then
    dr_find

    # Again when the job has started in the meantime and gave the record a new name.
    until [ -z "$dr_shown" ] || {
        dr_inspect "$dr_shown"
        [ -e "$dr_shown" ]
    }; do
        dr_find
    done

    if [ -z "$dr_shown" ]; then
        dr_print state none
        echo "deployraft: log"
        exit
    fi

    dr_print state "$dr_state"
    dr_print now "$(date +%s)"
    dr_print_time started "$dr_requested"
    dr_print_time finished "$dr_finished"
    dr_print exit "$dr_result"
    dr_print commit "$dr_revision"
    dr_print reason "$dr_reason"
    dr_print scheduled "$dr_next"
    dr_print scheduled-state "$dr_next_state"

    # The job came while the deployment shown here was running, so its own record is not shown.
    # The numbers are equal when both started at the same moment. They are compared, because an
    # older deployment of the same second has the same reason.
    if [ "$dr_blocked_by" = "busy-$dr_requested-$dr_app" ] && [ "$dr_blocked_order" -ge "$dr_created" ]; then
        dr_print blocked "$dr_blocked"
    fi

    echo "deployraft: log"

    case $dr_action-$dr_state in
        # The log is empty, and the record can get a new name at any moment.
        status-scheduled | status-overdue) ;;
        status-*) tail -c 16384 "$dr_shown/log" ;;
        *) cat "$dr_shown/log" ;;
    esac

    exit
fi

if [ -n "$dr_at" ]; then
    command -v at >/dev/null || dr_refuse at
    # at also needs the directory it is called from, when the job starts. That one is checked
    # by the job itself, so it stays in the home directory.
    (cd -- "$dr_directory") || dr_refuse directory
else
    cd -- "$dr_directory" || dr_refuse directory
fi

# Read from standard input, because older dash and BusyBox ignore -n together with -c and run
# the command. The message is hidden, because bash quotes the command.
printf "%s\n" "$dr_command" | /bin/sh -n 2>/dev/null || dr_refuse syntax

dr_create

# shortcut: when the network fails right here, the lock stays taken until the server notices it,
# end the wait for the line below after a minute when that blocks somebody.
# In a subshell, because writing to a broken connection ends the shell that does it.
(echo "deployraft: ready" >&2)

if ! read -r dr_start || [ "$dr_start" != start ]; then
    if [ -n "$dr_at" ]; then
        mv "$dr_record/scheduled" "$dr_record/not-started-connection"
    else
        mv "$dr_record/process" "$dr_record/not-started-connection"
    fi

    exit 1
fi

if [ -n "$dr_at" ]; then
    # On Red Hat at runs the job in $SHELL. The command gets the original value back.
    dr_queue=$(
        printf "%s\n" "SHELL='$SHELL'" "dr_pending=$dr_id" "$dr_script" | SHELL=/bin/sh at -v "$dr_at" 2>&1
    )
    dr_exit=$?

    # Saved before it is printed, because the connection may be broken.
    if [ "$dr_exit" = 0 ]; then
        # This fails without harm when the job has already started and renamed the record.
        { printf "%s\n" "$dr_queue" >"$dr_record/scheduled"; } 2>/dev/null
    else
        rm -rf "$dr_record"
    fi

    printf "%s\n" "$dr_queue"
else
    exec 3<"$dr_record/log"
    dr_follow &
    dr_follower=$!
    dr_run

    # Stopped before saving the result, which must not wait for a broken connection. What it
    # has not copied yet is copied here, because both read from the same place in the file.
    kill "$dr_follower"
    dr_save
    { wait "$dr_follower"; } 2>/dev/null
    cat <&3
fi

echo "deployraft: finished $dr_exit" >&2
