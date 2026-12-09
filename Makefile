# GNOME VR Bridge — convenience targets
#
# The daemon must be running for the test targets:
#   scripts/start-bridge.sh   (approve the portal consent dialog once)

.PHONY: build release test dbus-test extension-test soak vr-check pw-diag install uninstall clean

build:
	cd bridge && cargo build

release:
	cd bridge && cargo build --release

test:
	./tests/run-simultaneous-test.sh /tmp/opencode/maketest
	python3 tests/analyze.py /tmp/opencode/maketest

dbus-test:
	python3 tests/dbus-test.py

extension-test:
	./tests/extension-test.sh

soak:
	./scripts/soak-test.sh 30

vr-check:
	./scripts/check-vr-stack.sh

pw-diag:
	./scripts/diagnose-pipewire.sh

install:
	./packaging/install.sh

uninstall:
	./packaging/uninstall.sh

clean:
	cd bridge && cargo clean