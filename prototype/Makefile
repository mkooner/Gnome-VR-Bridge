# SPDX-License-Identifier: GPL-3.0-only
CC ?= gcc
CFLAGS ?= -O2 -g -Wall -Wextra -Wno-unused-parameter
PKGS := libei-1.0 liboeffis-1.0
LIBS := $(shell pkg-config --libs $(PKGS)) -lm

eis-proto: eis-proto.c
	$(CC) $(CFLAGS) $(shell pkg-config --cflags $(PKGS)) -o $@ $< $(LIBS)

clean:
	rm -f eis-proto

.PHONY: clean
