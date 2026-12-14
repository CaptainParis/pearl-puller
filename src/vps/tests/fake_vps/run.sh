#!/bin/sh
# Start the fake VPS and seed it:
#   tests/fake_vps/run.sh /path/to/pearl_puller
# then, as on a real VPS:
#   docker exec -it dripleaf-vps python3 /src/dripleaf_setup.py --binary /root/pearl_puller
#   docker exec -it dripleaf-vps dripleaf
# It uses the host network so the bots can reach a local test server on
# 127.0.0.1:25565 (every fake ZenithProxy points there); they are offline
# accounts only. Privileged because systemd runs inside. Remove it with:
#   docker rm -f dripleaf-vps
set -e
here=$(cd "$(dirname "$0")" && pwd)
vps=$(cd "$here/../.." && pwd)
docker build -q -t dripleaf-fakevps "$here" >/dev/null
docker rm -f dripleaf-vps >/dev/null 2>&1 || true
docker run -d -t -e container=docker --name dripleaf-vps --network host \
  --cgroupns=private --privileged --tmpfs /run --tmpfs /run/lock --tmpfs /tmp \
  -v "$vps:/src:ro" dripleaf-fakevps >/dev/null
sleep 5
[ -n "$1" ] && docker cp "$1" dripleaf-vps:/root/pearl_puller
docker exec dripleaf-vps bash /src/tests/fake_vps/seed.sh
echo "fake VPS 'dripleaf-vps' is up"
