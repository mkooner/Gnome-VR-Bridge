// SPDX-License-Identifier: GPL-3.0-only
/*
 * uinput-sim.c — Kernel-level input simulator for GNOME VR Bridge testing.
 *
 * Creates virtual mouse + keyboard devices via /dev/uinput. These go through
 * the full kernel -> libinput -> Mutter pipeline, i.e. they are
 * indistinguishable from physical hardware at the compositor level.
 * Used to simulate the "physical" input source in automated simultaneous
 * input tests without requiring a human to move the real mouse.
 *
 * Requires write access to /dev/uinput (group `input` on Arch).
 *
 * Commands (each keeps the devices alive until --duration expires or quit):
 *   --move dx dy         relative mouse move
 *   --click [hexbtn]     button press+release (default 0x110 left)
 *   --scroll dy          wheel scroll
 *   --type TEXT          type text (a-zA-Z0-9 space, shift for uppercase)
 *   --key CODE down|up   raw evdev keycode
 *   --hold CODE MS       hold keycode for MS milliseconds
 *   --serve              read commands from stdin (one per line), like eis-proto
 *
 * Build: cc -O2 -o uinput-sim uinput-sim.c
 */

#include <errno.h>
#include <fcntl.h>
#include <linux/input.h>
#include <linux/uinput.h>
#include <poll.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/ioctl.h>

#define BTN_LEFT   0x110
#define BTN_RIGHT  0x111
#define BTN_MIDDLE 0x112

static int uinput_fd = -1;
static int mouse_fd = -1;
static int kbd_fd = -1;

static void msleep(unsigned ms)
{
	struct timespec req = { .tv_sec = ms / 1000, .tv_nsec = (long)(ms % 1000) * 1000000 };
	nanosleep(&req, NULL);
}

static uint64_t now_ms(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (uint64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

#define SIMLOG(fmt, ...) \
	printf("[sim %llu] " fmt "\n", (unsigned long long)now_ms(), ##__VA_ARGS__)

static int write_ev(int fd, uint16_t type, uint16_t code, int32_t value)
{
	struct input_event ev;
	struct timeval tv;
	gettimeofday(&tv, NULL);
	memset(&ev, 0, sizeof(ev));
	ev.time = tv;
	ev.type = type;
	ev.code = code;
	ev.value = value;
	ssize_t n = write(fd, &ev, sizeof(ev));
	return n == sizeof(ev) ? 0 : -1;
}

static void syn(int fd)
{
	write_ev(fd, EV_SYN, SYN_REPORT, 0);
}

/* minimal evdev map: letters, digits, space, common keys */
struct key_entry { char c; uint16_t code; };
static const struct key_entry keymap[] = {
	{'a',30},{'b',48},{'c',46},{'d',32},{'e',18},{'f',33},{'g',34},{'h',35},
	{'i',23},{'j',36},{'k',37},{'l',38},{'m',50},{'n',49},{'o',24},{'p',25},
	{'q',16},{'r',19},{'s',31},{'t',20},{'u',22},{'v',47},{'w',17},{'x',45},
	{'y',21},{'z',44},
	{'0',11},{'1',2},{'2',3},{'3',4},{'4',5},{'5',6},{'6',7},{'7',8},{'8',9},{'9',10},
	{' ',57},{'\n',28},{'\t',15},{'-',12},{'=',13},{'[',26},{']',27},{'\\',43},
	{';',39},{'\'',40},{'`',41},{',',51},{'.',52},{'/',53},
};
#define KEY_SHIFT_L 42

static uint16_t char_to_keycode(char c, bool *needs_shift)
{
	*needs_shift = false;
	if (c >= 'A' && c <= 'Z') { *needs_shift = true; c = c - 'A' + 'a'; }
	for (size_t i = 0; i < sizeof(keymap)/sizeof(keymap[0]); i++) {
		if (keymap[i].c == c)
			return keymap[i].code;
	}
	return 0;
}

static bool create_devices(void)
{
	struct uinput_setup setup;

	uinput_fd = open("/dev/uinput", O_WRONLY | O_NONBLOCK | O_CLOEXEC);
	if (uinput_fd < 0) {
		perror("open /dev/uinput (need group `input` or root)");
		return false;
	}

	/* --- mouse device --- */
	mouse_fd = open("/dev/uinput", O_WRONLY | O_NONBLOCK | O_CLOEXEC);
	if (mouse_fd < 0) { perror("open /dev/uinput (mouse)"); return false; }
	ioctl(mouse_fd, UI_SET_EVBIT, EV_REL);
	ioctl(mouse_fd, UI_SET_RELBIT, REL_X);
	ioctl(mouse_fd, UI_SET_RELBIT, REL_Y);
	ioctl(mouse_fd, UI_SET_RELBIT, REL_WHEEL);
	ioctl(mouse_fd, UI_SET_EVBIT, EV_KEY);
	ioctl(mouse_fd, UI_SET_KEYBIT, BTN_LEFT);
	ioctl(mouse_fd, UI_SET_KEYBIT, BTN_RIGHT);
	ioctl(mouse_fd, UI_SET_KEYBIT, BTN_MIDDLE);
	memset(&setup, 0, sizeof(setup));
	setup.id.bustype = BUS_USB;
	setup.id.vendor = 0x1234;
	setup.id.product = 0x0001;
	snprintf(setup.name, sizeof(setup.name), "gvrb-sim-mouse");
	ioctl(mouse_fd, UI_DEV_SETUP, &setup);
	if (ioctl(mouse_fd, UI_DEV_CREATE) < 0) {
		perror("UI_DEV_CREATE mouse");
		return false;
	}

	/* --- keyboard device --- */
	kbd_fd = open("/dev/uinput", O_WRONLY | O_NONBLOCK | O_CLOEXEC);
	if (kbd_fd < 0) { perror("open /dev/uinput (kbd)"); return false; }
	ioctl(kbd_fd, UI_SET_EVBIT, EV_KEY);
	/* all keys in map + shift */
	for (size_t i = 0; i < sizeof(keymap)/sizeof(keymap[0]); i++)
		ioctl(kbd_fd, UI_SET_KEYBIT, keymap[i].code);
	ioctl(kbd_fd, UI_SET_KEYBIT, KEY_SHIFT_L);
	ioctl(kbd_fd, UI_SET_KEYBIT, 29);  /* ctrl */
	ioctl(kbd_fd, UI_SET_KEYBIT, 56);  /* alt */
	ioctl(kbd_fd, UI_SET_KEYBIT, 125); /* super */
	ioctl(kbd_fd, UI_SET_KEYBIT, 1);   /* esc */
	memset(&setup, 0, sizeof(setup));
	setup.id.bustype = BUS_USB;
	setup.id.vendor = 0x1234;
	setup.id.product = 0x0002;
	snprintf(setup.name, sizeof(setup.name), "gvrb-sim-keyboard");
	ioctl(kbd_fd, UI_DEV_SETUP, &setup);
	if (ioctl(kbd_fd, UI_DEV_CREATE) < 0) {
		perror("UI_DEV_CREATE keyboard");
		return false;
	}

	printf("[sim] created gvrb-sim-mouse + gvrb-sim-keyboard via uinput\n");
	/* give libinput/mutter a moment to notice the devices */
	msleep(300);
	return true;
}

static void destroy_devices(void)
{
	if (mouse_fd >= 0) { ioctl(mouse_fd, UI_DEV_DESTROY); close(mouse_fd); mouse_fd = -1; }
	if (kbd_fd >= 0)   { ioctl(kbd_fd, UI_DEV_DESTROY); close(kbd_fd); kbd_fd = -1; }
	if (uinput_fd >= 0) { close(uinput_fd); uinput_fd = -1; }
	printf("[sim] devices destroyed\n");
}

static void do_move(int dx, int dy)
{
	write_ev(mouse_fd, EV_REL, REL_X, dx);
	write_ev(mouse_fd, EV_REL, REL_Y, dy);
	syn(mouse_fd);
	SIMLOG("move %d,%d", dx, dy);
}

static void do_click(uint32_t button)
{
	do_click_hold(button, 30);
}

static void do_click_hold(uint32_t button, int hold_ms)
{
	write_ev(mouse_fd, EV_KEY, button, 1);
	syn(mouse_fd);
	if (hold_ms > 0) msleep((unsigned)hold_ms);
	write_ev(mouse_fd, EV_KEY, button, 0);
	syn(mouse_fd);
	SIMLOG("click 0x%x hold=%dms", button, hold_ms);
}

static void do_scroll(int dy)
{
	write_ev(mouse_fd, EV_REL, REL_WHEEL, dy);
	syn(mouse_fd);
	SIMLOG("scroll %d", dy);
}

static void do_type(const char *text)
{
	for (const char *t = text; *t; t++) {
		bool shift = false;
		uint16_t code = char_to_keycode(*t, &shift);
		if (!code) { SIMLOG("skip char '%c'", *t); continue; }
		if (shift) write_ev(kbd_fd, EV_KEY, KEY_SHIFT_L, 1);
		write_ev(kbd_fd, EV_KEY, code, 1);
		syn(kbd_fd);
		msleep(15);
		write_ev(kbd_fd, EV_KEY, code, 0);
		syn(kbd_fd);
		if (shift) write_ev(kbd_fd, EV_KEY, KEY_SHIFT_L, 0);
		syn(kbd_fd);
		msleep(15);
	}
	SIMLOG("typed '%s'", text);
}

static void do_key(uint16_t code, bool press)
{
	write_ev(kbd_fd, EV_KEY, code, press ? 1 : 0);
	syn(kbd_fd);
	SIMLOG("key %u %s", code, press ? "down" : "up");
}

static void do_hold(uint16_t code, unsigned ms)
{
	do_key(code, true);
	msleep(ms);
	do_key(code, false);
}

/* command parsing shared by one-shot and --serve modes */
static bool run_command(char *line)
{
	char arg1[64] = {0}, arg2[64] = {0}, arg3[256] = {0};
	int n = sscanf(line, "%63s %63s %255s", arg1, arg2, arg3);
	if (n < 1) return true;

	if (!strcmp(arg1, "move") && n >= 3)      do_move(atoi(arg2), atoi(arg3));
	else if (!strcmp(arg1, "click"))          {
		/* click [btn] [hold_ms] — hold_ms defaults to 30; 0 = tap */
		uint32_t btn = (n >= 2) ? (uint32_t)strtol(arg2, NULL, 0) : BTN_LEFT;
		int hold = (n >= 3) ? atoi(arg3) : 30;
		do_click_hold(btn, hold);
	}
	else if (!strcmp(arg1, "scroll") && n >= 2) do_scroll(atoi(arg2));
	else if (!strcmp(arg1, "type") && n >= 2) {
		/* rejoin: type takes the rest of the line */
		char *p = strchr(line, ' ');
		if (p) do_type(p + 1);
	}
	else if (!strcmp(arg1, "key") && n >= 3)  do_key((uint16_t)strtol(arg2, NULL, 0), !strcmp(arg3, "down"));
	else if (!strcmp(arg1, "hold") && n >= 3) do_hold((uint16_t)strtol(arg2, NULL, 0), (unsigned)atoi(arg3));
	else if (!strcmp(arg1, "quit"))           return false;
	else SIMLOG("unknown/invalid command: %s", line);
	return true;
}

int main(int argc, char **argv)
{
	setvbuf(stdout, NULL, _IOLBF, 0); /* line-buffered: logs must stream when redirected */
	bool serve = false;
	uint64_t duration_s = 0; /* 0 = run commands then exit */

	for (int i = 1; i < argc; i++) {
		if (!strcmp(argv[i], "--serve")) serve = true;
		else if (!strcmp(argv[i], "--duration") && i + 1 < argc)
			duration_s = (uint64_t)atol(argv[++i]);
		else {
			/* one-shot command mode: forward to run_command */
			if (!create_devices()) return 1;
			/* rebuild argv as a command line */
			char cmd[512] = {0};
			for (int j = i; j < argc && strlen(cmd) < 400; j++)
				snprintf(cmd + strlen(cmd), sizeof(cmd) - strlen(cmd), "%s ", argv[j]);
			run_command(cmd);
			msleep(200);
			destroy_devices();
			return 0;
		}
	}

	if (!create_devices()) return 1;

	if (serve) {
		printf("[sim] serve mode: reading commands from stdin\n");
		char line[512];
		while (fgets(line, sizeof(line), stdin)) {
			line[strcspn(line, "\n")] = 0;
			if (!line[0]) continue;
			if (!run_command(line)) break;
		}
	} else if (duration_s > 0) {
		msleep((unsigned)(duration_s * 1000));
	}

	destroy_devices();
	return 0;
}
