#!/bin/sh
# SPDX-License-Identifier: MIT
#
# Builds the website and copies it to the Coolify host, where an nginx
# container (Coolify service "rgit-site") serves /data/sites/rgit-scm/html
# under https://rgit-scm.org/. nginx picks up new files without a restart.
#
#   site/deploy/deploy.sh            draft build (what is online now)
#   site/deploy/deploy.sh --release  release build (fails while the page is unfinished)
#
# Needs ssh access to the Proxmox host; the site lives in container 102.
set -eu

HOST=${RGIT_SITE_HOST:-root@37.27.49.103}
CT=${RGIT_SITE_CT:-102}
DEST=/data/sites/rgit-scm

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

python3 "$root/site/build.py" --out "$tmp/html" "$@"
cp "$here/nginx.conf" "$tmp/nginx.conf"
tar -C "$tmp" -czf "$tmp/site.tgz" html nginx.conf

scp -q -P 22 "$tmp/site.tgz" "$HOST:/tmp/rgit-site.tgz"
ssh -p 22 "$HOST" "pct push $CT /tmp/rgit-site.tgz /tmp/rgit-site.tgz && rm -f /tmp/rgit-site.tgz && pct exec $CT -- sh -c '
  set -e
  mkdir -p $DEST/new
  tar --no-same-owner -xzf /tmp/rgit-site.tgz -C $DEST/new
  rm -f /tmp/rgit-site.tgz
  mkdir -p $DEST/html
  cp $DEST/new/nginx.conf $DEST/nginx.conf
  # replace the contents in place: the container bind-mounts the directory itself
  find $DEST/html -mindepth 1 -delete
  cp -a $DEST/new/html/. $DEST/html/
  chmod -R a+rX $DEST/html $DEST/nginx.conf
  rm -rf $DEST/new
'"
echo "deployed to $HOST (CT $CT): $DEST"
