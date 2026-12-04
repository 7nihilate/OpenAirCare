# OpenAirCare Live: the automatic login on the first console starts the
# app. Other consoles (Ctrl+Alt+F2) stay plain shells for troubleshooting.
# The file name has to sort before live-config's own zz-live-config_xinit.sh,
# which would start a bare X session instead.
if [ "$(id -u)" -ne 0 ] && [ -z "${DISPLAY:-}" ] && [ "$(tty 2>/dev/null)" = /dev/tty1 ]; then
    exec /usr/local/bin/openaircare-tty
fi
