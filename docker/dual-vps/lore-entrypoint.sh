#!/bin/sh
set -eu

mkdir -p /run/sshd /etc/ssh/host_keys /var/lib/lore/.ssh
chmod 0755 /run/sshd

if [ ! -f /etc/ssh/host_keys/ssh_host_ed25519_key ]; then
  ssh-keygen -q -t ed25519 -N "" -f /etc/ssh/host_keys/ssh_host_ed25519_key
fi

chown lore:lore /var/lib/lore
chmod 0700 /var/lib/lore
chown lore:lore /var/lib/lore/.ssh
chmod 0700 /var/lib/lore/.ssh

exec /usr/sbin/sshd -D -e
