#!/bin/sh
set -eu

mkdir -p /run/sshd /etc/ssh/host_keys /var/lib/lore/.ssh /home/git/.ssh /srv/git
chmod 0755 /run/sshd

if [ ! -f /etc/ssh/host_keys/ssh_host_ed25519_key ]; then
  ssh-keygen -q -t ed25519 -N "" -f /etc/ssh/host_keys/ssh_host_ed25519_key
fi

# Enforce ownership and modes on every start (required for fresh named volumes).
chown lore:git /var/lib/lore
chmod 2770 /var/lib/lore
chown lore:lore /var/lib/lore/.ssh
chmod 0700 /var/lib/lore/.ssh

chown git:git /home/git/.ssh
chmod 0700 /home/git/.ssh
chown git:git /srv/git
chmod 2775 /srv/git

# Pre-create lore.db as 0660 lore:git because SQLite's default file creation mode
# (SQLITE_DEFAULT_FILE_PERMISSIONS=0644) omits group-write even under umask 0007.
# Existing mode 0660 is preserved and mirrored to -wal/-shm for both lore and git.
if [ ! -e /var/lib/lore/lore.db ]; then
  install -o lore -g git -m 0660 /dev/null /var/lib/lore/lore.db
fi

exec /usr/sbin/sshd -D -e
