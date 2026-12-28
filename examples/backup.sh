#!/bin/sh
# Copies what goodshed keeps into a new folder, also while it runs. Needs sqlite3.
#
#   examples/backup.sh /var/lib/goodshed /backup/2026-12-28
set -eu
umask 077
from=$(cd "$1" && pwd)
mkdir "$2"
to=$(cd "$2" && pwd)

# goodshed's private key, if it is connected to stationmaster.
if [ -f "$from/identity.key" ]; then
  cp -p "$from/identity.key" "$to/"
fi
mkdir "$to/tenants"
for tenant in "$from"/tenants/*/; do
  [ -f "$tenant/goodshed.db" ] || continue
  copy=$to/tenants/$(basename "$tenant")
  mkdir "$copy"
  # The database first: every file that it lists is there already, and stays for `storage.keep_unused`.
  # Copying it like any other file could give a broken one, as goodshed may be writing to it.
  (cd "$copy" && sqlite3 -cmd '.timeout 5000' "$tenant/goodshed.db" "VACUUM INTO 'goodshed.db'")
  if [ -d "$tenant/files" ]; then
    cp -Rp "$tenant/files" "$copy/"
  fi
done
sync
