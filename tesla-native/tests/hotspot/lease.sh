#!/bin/sh
# udhcpc 回调：记录租约，好核对有没有下发网关和 DNS。
[ "$1" = bound ] || exit 0
printf 'ip=%s\nrouter=%s dns=%s\n' "$ip" "$router" "$dns" >/run/lease
ip addr flush dev "$interface"; ip addr add "$ip/24" dev "$interface"
