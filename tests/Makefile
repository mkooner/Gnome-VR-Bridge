# SPDX-License-Identifier: GPL-3.0-only
CC ?= gcc
CFLAGS ?= -O2 -g -Wall -Wextra -Wno-unused-parameter

capture-observe: capture-observe.c
	$(CC) $(CFLAGS) $(shell pkg-config --cflags libei-1.0 gio-2.0) -o $@ $< $(shell pkg-config --libs libei-1.0 gio-2.0)

uinput-sim: uinput-sim.c
	$(CC) $(CFLAGS) -o $@ $<

all: capture-observe uinput-sim

clean:
	rm -f capture-observe uinput-sim

.PHONY: all clean
