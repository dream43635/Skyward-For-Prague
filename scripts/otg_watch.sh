#!/system/bin/sh
set +e
tc=/sys/class/typec/port0
role=/sys/class/usb_role/16751000.usb0-role-switch/role
cc=/sys/class/power_supply/battery/cc_toggle
udc=/config/usb_gadget/g1/UDC
log=/tmp/otg_watch.log
: > $log
say() { echo "skyward-otg: $*" >> $log; echo "skyward-otg: $*" > /dev/kmsg; }
host() { grep -q '\[source\]' "$tc/power_role" 2>/dev/null && grep -q '\[host\]' "$tc/data_role" 2>/dev/null; }
partner() { [ -e "$tc-partner" ] 2>/dev/null; }
detached() { ! partner && [ "$(cat "$role" 2>/dev/null)" = none ]; }
config() { getprop sys.usb.config 2>/dev/null; }
bound() { cat "$udc" 2>/dev/null; }
last_bound=
to_gadget() {
    say "back to the gadget"
    host || echo 0 > "$cc" 2>/dev/null
    if [ -n "$last_bound" ] && [ -z "$(bound)" ]; then echo "$last_bound" > "$udc" 2>/dev/null; fi
}
to_host() {
    say "trying host mode"
    last_bound=$(bound)
    if [ -n "$last_bound" ]; then echo none > "$udc" 2>/dev/null; sleep 1; fi
    echo 0 > "$cc" 2>/dev/null; sleep 1; echo 1 > "$cc" 2>/dev/null
    echo dual > "$tc/port_type" 2>/dev/null
    i=0
    while [ $i -lt 20 ]; do
        if host; then say "host mode on: data=$(cat $tc/data_role) power=$(cat $tc/power_role)"; return 0; fi
        sleep 1; i=$((i+1))
    done
    say "host mode did not take: data=$(cat $tc/data_role) power=$(cat $tc/power_role) role=$(cat $role) bound=$(bound)"
    return 1
}
say "watcher started cfg=$(config) bound=$(bound) role=$(cat $role) data=$(cat $tc/data_role) power=$(cat $tc/power_role)"
i=0
while [ $i -lt 150 ]; do
    i=$((i+1))
    if host; then
        say "in host; wait drive pull"
        while host; do sleep 2; done
        to_gadget; continue
    fi
    if partner || [ "$(cat $role 2>/dev/null)" = device ]; then
        if [ -n "$last_bound" ] && [ -z "$(bound)" ]; then echo "$last_bound" > "$udc" 2>/dev/null; fi
        sleep 2; continue
    fi
    if detached; then
        say "detached: data=$(cat $tc/data_role) power=$(cat $tc/power_role) role=$(cat $role) cfg=$(config)"
        to_host || to_gadget
    fi
    sleep 1
done
say "watcher exit"