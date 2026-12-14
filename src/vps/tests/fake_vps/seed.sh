#!/bin/bash
# Runs inside the container (run.sh).
# Five ZenithProxy installs, all running:
# - /root/ZenithProxy: tmux, an @reboot cron line, pearls incl. "base" (not a
#   known player) and Tester's at 14 -50 0; tail -f, less and nano are open in
#   its folder in another tmux session and must survive;
# - /home/steve/zenith2: a systemd unit with WorkingDirectory, a webhook;
# - /opt/zw: a unit that runs a wrapper script outside the folder,
#   Restart=always;
# - /opt/zloop: a screen running `while true; do ./launch; done`;
# - /srv/farm: started by hand with nohup, its server address a port that
#   nothing listens on (the setup notices the bot can't get on and offers
#   to fix the address);
# - a sibling /root/ZenithProxy-old cron line that must stay on, and a
#   `cd ~/zrel` cron line that can only be warned about.
# discord.com points at 127.0.0.1, so the fake webhook goes nowhere.
set -e
python3 /src/tests/fake_zenith.py / >/dev/null
useradd -m steve 2>/dev/null || true
loop='#!/bin/sh\nwhile true; do sleep 30; done\n'
printf "$loop" > /root/ZenithProxy/launch
printf '#!/bin/sh\nexec python3 -c "import time\nwhile True: time.sleep(30)" launcher-py.zip\n' > /home/steve/zenith2/launch.sh
chmod +x /root/ZenithProxy/launch /home/steve/zenith2/launch.sh
python3 - <<'P'
import json
p="/home/steve/zenith2/config.json"; c=json.load(open(p))
c["authentication"]["accountType"]="offline"; c["client"]["server"]["address"]="127.0.0.1"
json.dump(c,open(p,"w"),indent=2)
p="/root/ZenithProxy/config.json"; c=json.load(open(p))
c["client"]["extra"]["pearlLoader"]["pearls"].append({"id":"base","x":5,"y":-58,"z":0})
c["client"]["extra"]["pearlLoader"]["pearls"].append({"id":"Tester","x":14,"y":-50,"z":0})
c["server"]["extra"]["whitelist"]["whitelist"].append({"username":"Tester","uuid":"f3d28cb0-7225-3cb1-baeb-2dadd2be89ae","lastRefreshed":1})
json.dump(c,open(p,"w"),indent=2)
P
chown -R steve:steve /home/steve
# a sibling folder with its own @reboot line: must stay on
mkdir -p /root/ZenithProxy-old && echo "@reboot root cd /root/ZenithProxy-old && ./other" >> /etc/crontab
# wrapper unit (script outside the folder, Restart=always)
mkdir -p /opt/zw && cp -r /root/ZenithProxy/. /opt/zw/
python3 - <<'P'
import json
p="/opt/zw/config.json"; c=json.load(open(p)); c["authentication"]["username"]="WrapBot"
c["client"]["extra"]["pearlLoader"]["pearls"]=[]; json.dump(c,open(p,"w"),indent=2)
P
printf '#!/bin/sh\ncd /opt/zw && exec ./launch\n' > /usr/local/bin/start-zw.sh; chmod +x /usr/local/bin/start-zw.sh
printf '[Service]\nExecStart=/usr/local/bin/start-zw.sh\nRestart=always\nRestartSec=5\n[Install]\nWantedBy=multi-user.target\n' > /etc/systemd/system/zw.service
# relative-path cron autostart (only warned about)
echo "@reboot cd ~/zrel && ./launch.sh" > /var/spool/cron/crontabs/root 2>/dev/null || { mkdir -p /var/spool/cron/crontabs; echo "@reboot cd ~/zrel && ./launch.sh" > /var/spool/cron/crontabs/root; }
printf '[Unit]\nDescription=zenith2\n[Service]\nUser=steve\nWorkingDirectory=/home/steve/zenith2\nExecStart=/home/steve/zenith2/launch.sh\n[Install]\nWantedBy=multi-user.target\n' > /etc/systemd/system/zenith2.service
systemctl daemon-reload; systemctl enable --now zenith2 zw 2>/dev/null
# ZenithProxy in tmux, plus an admin's less / tail -f / nano open in its folder
cd /root/ZenithProxy && tmux new -d -s zenith ./launch
tmux new -d -s admin -c /root/ZenithProxy "tail -f log/latest.log"
tmux new-window -t admin -c /root/ZenithProxy "less launch"
tmux new-window -t admin -c /root/ZenithProxy "nano config.json"
sleep 1
mkdir -p /opt/zloop && cp -r /opt/zw/. /opt/zloop/
python3 - <<'P'
import json
p="/opt/zloop/config.json"; c=json.load(open(p)); c["authentication"]["username"]="LoopBot"
json.dump(c,open(p,"w"),indent=2)
P
cd /opt/zloop && screen -dmS loop sh -c "while true; do ./launch; sleep 2; done"
mkdir -p /srv/farm && cp -r /opt/zw/. /srv/farm/
python3 - <<'P'
import json
p="/srv/farm/config.json"; c=json.load(open(p)); c["authentication"]["username"]="FarmBot"
c["client"]["server"]["port"]=25566; json.dump(c,open(p,"w"),indent=2)
P
cd /srv/farm && nohup ./launch >/dev/null 2>&1 &
echo 127.0.0.1 discord.com discordapp.com >> /etc/hosts
