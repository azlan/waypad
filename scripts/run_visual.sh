#!/usr/bin/env bash
# Run the randomized visual test in a private headless sway session.
# Everything stays under ~/tmp/waypad-test; only the sway/waypad PIDs
# started here are killed afterwards.
#
# Concurrent invocations are serialized with flock (two loops sharing
# one runtime dir clobbered each other's logs and pgrep results once).
# Each run appends a progress line to progress.log, monitorable over
# ssh at any time:   tail -f ~/tmp/waypad-test/progress.log
set -u
BASE=~/tmp/waypad-test
mkdir -p "$BASE"
exec 9>"$BASE/run.lock"
flock 9

SEED=${1:-42}
STEPS=${2:-40}
R=$BASE/run
mkdir -p "$R"
chmod 700 "$R"
export XDG_RUNTIME_DIR=$R
export WAYPAD_VIS_DIR=$BASE/visual-$SEED
APP_LOG=$BASE/app-$SEED.log
echo "$(date +%H:%M:%S) START seed=$SEED steps=$STEPS" >> $BASE/progress.log

# Fixture copy (never edit the real file).
cp /etc/services $BASE/fixture.txt 2>/dev/null || seq 1 400 > $BASE/fixture.txt

cat > $BASE/sway.conf <<'EOF'
output HEADLESS-1 resolution 1280x800
EOF
setsid env WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman \
  sway -c $BASE/sway.conf > $BASE/sway.log 2>&1 &
SWAY_PID=$!
sleep 2
WL=$(ls "$R" | grep -E '^wayland-[0-9]+$' | head -n 1)
if [ -z "$WL" ]; then
  echo "$(date +%H:%M:%S) seed=$SEED NO-WAYLAND-SOCKET" >> $BASE/progress.log
  kill $SWAY_PID
  exit 1
fi
export WAYLAND_DISPLAY=$WL

cd $BASE
./waypad fixture.txt > $APP_LOG 2>&1 &
APP_PID=$!
sleep 2

python3 $BASE/visual_fuzz.py "$SEED" "$STEPS" | tee -a $BASE/progress.log

kill $APP_PID 2>/dev/null
sleep 0.5
kill -9 $APP_PID 2>/dev/null
kill $SWAY_PID 2>/dev/null
sleep 0.5
echo "$(date +%H:%M:%S) seed=$SEED panics=$(grep -c -i panic $APP_LOG) DONE" >> $BASE/progress.log
