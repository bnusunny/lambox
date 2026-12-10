#!/bin/sh
# Run inside a VM (through lmv exec). Lists the loopback TCP connections to the daemon port
# (9100 = 0x238C), with the uid owning each socket and whether any process in this guest
# holds it. An lmv exec's own stream is one of them, so the platform's side of a live
# connection shows up here.
port_hex=238C
echo "uid local remote state inode owner"
for table in /proc/net/tcp /proc/net/tcp6; do
  [ -r "$table" ] || continue
  tail -n +2 "$table" | while read -r _ local remote state _ _ _ uid _ inode _; do
    case "$local$remote" in *":$port_hex"*) ;; *) continue ;; esac
    owner=none
    for fd in /proc/[0-9]*/fd/*; do
      if [ "$(readlink "$fd" 2>/dev/null)" = "socket:[$inode]" ]; then
        pid=${fd#/proc/}
        pid=${pid%%/*}
        owner="pid $pid ($(cat /proc/"$pid"/comm 2>/dev/null))"
        break
      fi
    done
    echo "$uid $local $remote $state $inode $owner"
  done
done
