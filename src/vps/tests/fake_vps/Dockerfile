# A throwaway "VPS" for dripleaf_setup.py: Ubuntu 24.04 with systemd as PID 1.
# See run.sh.
FROM ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends systemd systemd-sysv python3 tmux screen curl ca-certificates procps cron nano less && rm -rf /var/lib/apt/lists/*
RUN systemctl mask systemd-logind.service getty.target console-getty.service systemd-udevd.service systemd-networkd.service systemd-resolved.service 2>/dev/null || true
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
