#!/bin/sh
set -eu

mkdir -p /run/sshd /etc/ssh/host_keys /home/git/.ssh /etc/lore-hook /srv/git
chmod 0755 /run/sshd

if [ ! -f /etc/ssh/host_keys/ssh_host_ed25519_key ]; then
  ssh-keygen -q -t ed25519 -N "" -f /etc/ssh/host_keys/ssh_host_ed25519_key
fi

chown git:git /home/git/.ssh
chmod 0700 /home/git/.ssh
chown git:git /etc/lore-hook
chmod 0700 /etc/lore-hook
chown git:git /srv/git
chmod 2775 /srv/git

exec /usr/sbin/sshd -D -e
