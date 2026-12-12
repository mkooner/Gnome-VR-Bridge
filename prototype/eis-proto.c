// SPDX-License-Identifier: GPL-3.0-only
/*
 * eis-proto.c — Minimal EIS virtual input prototype for GNOME VR Bridge.
 *
 * Proves the smallest possible thing: that we can create a virtual pointer
 * and keyboard via the XDG RemoteDesktop portal (liboeffis) + EIS (libei)
 * on GNOME/Mutter, and that they coexist with physical input.
 *
 * Build:  see Makefile (needs libei-1.0 >= 1.6 with liboeffis)
 *
 * Examples:
 *   eis-proto --list                     # show seat + devices Mutter creates
 *   eis-proto --circle 5                 # move virtual pointer in a circle
 *   eis-proto --click 0x110              # left click (BTN_LEFT)
 *   eis-proto --type "hello world"       # type UTF-8 text
 *   eis-proto --key 42 down              # raw evdev keycode press/release
 *   eis-proto --hold 42 800              # hold LEFTSHIFT 800ms, then C
 *   eis-proto --scroll -3                # scroll down
 *   eis-proto --abs 1280 720             # absolute pointer move
 *   eis-proto --rel 100 50               # relative pointer move
 *   eis-proto --soak 10                  # circle + periodic clicks for 10s
 */

#include <libei.h>
#include <liboeffis.h>

#include <errno.h>
#include <math.h>
#include <poll.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

/* --- evdev constants (subset) --- */
#define BTN_LEFT   0x110
#define BTN_RIGHT  0x111
#define BTN_MIDDLE 0x112
#define KEY_ESC      1
#define KEY_LCTRL   29
#define KEY_A       30
#define KEY_LSHIFT  42
#define KEY_ENTER   28
#define KEY_SPACE   57

typedef enum {
	CMD_LIST,
	CMD_CIRCLE,
	CMD_CLICK,
	CMD_TYPE,
	CMD_KEY,
	CMD_HOLD,
	CMD_SCROLL,
	CMD_ABS,
	CMD_REL,
	CMD_SOAK,
} command_kind;

typedef struct {
	command_kind kind;
	const char *text;      /* --type payload */
	uint32_t button;       /* --click */
	uint32_t keycode;      /* --key / --hold */
	bool key_press;        /* --key state */
	int32_t scroll_dy;     /* --scroll */
	double abs_x, abs_y;   /* --abs */
	double rel_x, rel_y;   /* --rel */
	double seconds;        /* --circle / --soak duration */
	uint32_t hold_ms;      /* --hold duration */
} command_t;

typedef struct {
	struct oeffis *oeffis;
	struct ei *ei;
	int eis_fd;            /* fd from portal, owned by oeffis (do not close) */

	struct ei_seat *seat;
	struct ei_device *pointer;    /* device with relative pointer capability */
	struct ei_device *pointer_abs; /* device with absolute pointer capability */
	struct ei_device *keyboard;   /* device with keyboard capability */
	bool pointer_ready;
	bool pointer_abs_ready;
	bool keyboard_ready;
	uint32_t emulate_seq;

	bool connected_to_eis;
	bool quit;
	int exit_code;
	bool serve;           /* long-lived mode: commands from stdin */

	command_t cmd;
	bool cmd_sent;
	uint64_t start_ms;
	uint64_t timeout_ms;
	uint64_t keepalive_ms;

	/* soak state */
	double circle_angle;
	uint64_t next_click_ms;
	uint64_t next_type_ms;
} proto_t;

static uint64_t now_ms(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (uint64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static void msleep(unsigned ms)
{
	struct timespec req = { .tv_sec = ms / 1000, .tv_nsec = (long)(ms % 1000) * 1000000 };
	nanosleep(&req, NULL);
}

static const char *cap_name(enum ei_device_capability cap)
{
	switch (cap) {
	case EI_DEVICE_CAP_POINTER:          return "pointer";
	case EI_DEVICE_CAP_POINTER_ABSOLUTE: return "pointer-abs";
	case EI_DEVICE_CAP_KEYBOARD:         return "keyboard";
	case EI_DEVICE_CAP_TOUCH:            return "touch";
	case EI_DEVICE_CAP_SCROLL:           return "scroll";
	case EI_DEVICE_CAP_BUTTON:           return "button";
	case EI_DEVICE_CAP_TEXT:             return "text";
	default:                             return "?";
	}
}

static void log_device(struct ei_device *d, const char *what)
{
	static const enum ei_device_capability caps[] = {
		EI_DEVICE_CAP_POINTER, EI_DEVICE_CAP_POINTER_ABSOLUTE,
		EI_DEVICE_CAP_KEYBOARD, EI_DEVICE_CAP_TOUCH,
		EI_DEVICE_CAP_SCROLL, EI_DEVICE_CAP_BUTTON, EI_DEVICE_CAP_TEXT,
	};
	const char *name = ei_device_get_name(d);
	printf("[proto] %s device '%s' (type=%d) caps:", what,
	       name ? name : "(null)", (int)ei_device_get_type(d));
	for (size_t i = 0; i < sizeof(caps)/sizeof(caps[0]); i++) {
		if (ei_device_has_capability(d, caps[i]))
			printf(" %s", cap_name(caps[i]));
	}
	printf("\n");
	fflush(stdout);
}

static void start_emulating(proto_t *p, struct ei_device *d)
{
	p->emulate_seq++;
	ei_device_start_emulating(d, p->emulate_seq);
}

/* ---------------------------------------------------------------- */
/* Command execution                                                  */
/* ---------------------------------------------------------------- */

static bool cmd_needs_pointer(const command_t *c)
{
	return c->kind == CMD_CIRCLE || c->kind == CMD_CLICK || c->kind == CMD_SCROLL ||
	       c->kind == CMD_REL || c->kind == CMD_SOAK;
}
static bool cmd_needs_keyboard(const command_t *c)
{
	return c->kind == CMD_TYPE || c->kind == CMD_KEY || c->kind == CMD_HOLD ||
	       c->kind == CMD_SOAK;
}

static void do_click(proto_t *p, struct ei_device *d, uint32_t button)
{
	ei_device_button_button(d, button, true);
	ei_device_button_button(d, button, false);
	ei_device_frame(d, ei_now(p->ei));
	printf("[proto] click button=0x%x\n", button);
}

static void do_scroll(proto_t *p, struct ei_device *d, int32_t dy)
{
	if (ei_device_has_capability(d, EI_DEVICE_CAP_SCROLL)) {
		ei_device_scroll_discrete(d, 0, dy);
	} else {
		ei_device_scroll_delta(d, 0, dy * 15.0);
	}
	ei_device_frame(d, ei_now(p->ei));
	printf("[proto] scroll dy=%d\n", dy);
}

static void do_key(proto_t *p, struct ei_device *d, uint32_t keycode, bool press)
{
	ei_device_keyboard_key(d, keycode, press);
	ei_device_frame(d, ei_now(p->ei));
	printf("[proto] key %u %s\n", keycode, press ? "down" : "up");
}

static void type_utf8(proto_t *p, struct ei_device *d, const char *text)
{
	ei_device_text_utf8(d, text);
	ei_device_frame(d, ei_now(p->ei));
	printf("[proto] typed utf8: %s\n", text);
}

/*
 * keysym fallback: send one XKB keysym per character (press+release).
 * For ASCII the keysym equals the character code; the EIS server is
 * responsible for synthesizing modifiers when the keysym requires them.
 */
static void type_keysym(proto_t *p, struct ei_device *d, const char *text)
{
	for (const unsigned char *t = (const unsigned char *)text; *t; t++) {
		uint32_t c = *t;
		ei_device_text_keysym(d, c, true);
		ei_device_text_keysym(d, c, false);
	}
	ei_device_frame(d, ei_now(p->ei));
	printf("[proto] typed keysym: %s\n", text);
}

static void run_command(proto_t *p)
{
	command_t *c = &p->cmd;
	struct ei_device *ptr = p->pointer;
	struct ei_device *kb = p->keyboard;

	switch (c->kind) {
	case CMD_LIST:
		printf("[proto] list done\n");
		break;
	case CMD_CLICK:
		if (ptr) do_click(p, ptr, c->button);
		break;
	case CMD_SCROLL:
		if (ptr) do_scroll(p, ptr, c->scroll_dy);
		break;
	case CMD_ABS: {
		struct ei_device *ap = p->pointer_abs;
		if (ap && ei_device_has_capability(ap, EI_DEVICE_CAP_POINTER_ABSOLUTE)) {
			ei_device_pointer_motion_absolute(ap, c->abs_x, c->abs_y);
			ei_device_frame(ap, ei_now(p->ei));
			printf("[proto] abs move %.0f,%.0f\n", c->abs_x, c->abs_y);
		} else if (ap) {
			printf("[proto] device lacks absolute capability\n");
		} else {
			printf("[proto] no absolute pointer device available\n");
		}
		break;
	}
	case CMD_REL:
		if (ptr) {
			ei_device_pointer_motion(ptr, c->rel_x, c->rel_y);
			ei_device_frame(ptr, ei_now(p->ei));
			printf("[proto] rel move %.0f,%.0f\n", c->rel_x, c->rel_y);
		}
		break;
	case CMD_TYPE:
		if (kb) {
			if (ei_device_has_capability(kb, EI_DEVICE_CAP_TEXT))
				type_utf8(p, kb, c->text);
			else
				type_keysym(p, kb, c->text);
		}
		break;
	case CMD_KEY:
		if (kb) do_key(p, kb, c->keycode, c->key_press);
		break;
	case CMD_HOLD: {
		/* hold `keycode` for hold_ms then release; if text given, type it while held */
		if (!kb) break;
		do_key(p, kb, c->keycode, true);
		msleep(c->hold_ms);
		do_key(p, kb, c->keycode, false);
		break;
	}
	case CMD_CIRCLE:
	case CMD_SOAK:
		/* handled incrementally in the poll loop */
		break;
	}
}

/* incremental circle/soak step, called from poll loop */
static void step_animated(proto_t *p)
{
	command_t *c = &p->cmd;
	uint64_t t = now_ms();
	struct ei_device *ptr = p->pointer;
	struct ei_device *kb = p->keyboard;

	if (c->kind == CMD_CIRCLE || c->kind == CMD_SOAK) {
		if (ptr && (t - p->start_ms) < (uint64_t)(c->seconds * 1000)) {
			p->circle_angle += 0.15;
			double cx = 1280.0 + 400.0 * cos(p->circle_angle);
			double cy = 720.0 + 250.0 * sin(p->circle_angle);
			if (ei_device_has_capability(ptr, EI_DEVICE_CAP_POINTER_ABSOLUTE)) {
				ei_device_pointer_motion_absolute(ptr, cx, cy);
			} else {
				ei_device_pointer_motion(ptr, 6.0 * cos(p->circle_angle + 1.57),
				                          6.0 * sin(p->circle_angle + 1.57));
			}
			ei_device_frame(ptr, ei_now(p->ei));
		}
		if (c->kind == CMD_SOAK && ptr && t >= p->next_click_ms &&
		    (t - p->start_ms) < (uint64_t)(c->seconds * 1000)) {
			do_click(p, ptr, BTN_LEFT);
			p->next_click_ms = t + 2000;
		}
		if (c->kind == CMD_SOAK && kb && t >= p->next_type_ms &&
		    (t - p->start_ms) < (uint64_t)(c->seconds * 1000)) {
			/* type a marker every ~5s (only useful with a text field focused) */
			char buf[32];
			snprintf(buf, sizeof(buf), "vr%llu ",
			         (unsigned long long)((t - p->start_ms) / 1000));
			if (ei_device_has_capability(kb, EI_DEVICE_CAP_TEXT))
				type_utf8(p, kb, buf);
			else
				type_keysym(p, kb, buf);
			p->next_type_ms = t + 5000;
		}
	}
}

/* ---------------------------------------------------------------- */
/* EIS event handling                                                 */
/* ---------------------------------------------------------------- */

static void handle_ei_event(proto_t *p, struct ei_event *ev)
{
	enum ei_event_type type = ei_event_get_type(ev);

	switch (type) {
	case EI_EVENT_CONNECT:
		printf("[proto] EIS connected (sender mode)\n");
		break;
	case EI_EVENT_DISCONNECT:
		printf("[proto] EIS disconnected by server\n");
		p->quit = true;
		p->exit_code = 2;
		break;
	case EI_EVENT_SEAT_ADDED: {
		struct ei_seat *seat = ei_event_get_seat(ev);
		p->seat = seat;
		printf("[proto] seat added '%s' caps:", ei_seat_get_name(seat));
		static const enum ei_device_capability caps[] = {
			EI_DEVICE_CAP_POINTER, EI_DEVICE_CAP_POINTER_ABSOLUTE,
			EI_DEVICE_CAP_KEYBOARD, EI_DEVICE_CAP_TOUCH,
			EI_DEVICE_CAP_SCROLL, EI_DEVICE_CAP_BUTTON, EI_DEVICE_CAP_TEXT,
		};
		for (size_t i = 0; i < sizeof(caps)/sizeof(caps[0]); i++) {
			if (ei_seat_has_capability(seat, caps[i]))
				printf(" %s", cap_name(caps[i]));
		}
		printf("\n");
		/* Bind everything we might use. Server creates virtual devices. */
		ei_seat_bind_capabilities(seat,
			EI_DEVICE_CAP_POINTER,
			EI_DEVICE_CAP_POINTER_ABSOLUTE,
			EI_DEVICE_CAP_KEYBOARD,
			EI_DEVICE_CAP_BUTTON,
			EI_DEVICE_CAP_SCROLL,
			EI_DEVICE_CAP_TEXT,
			NULL);
		printf("[proto] bound capabilities: pointer pointer-abs keyboard button scroll text\n");
		break;
	}
	case EI_EVENT_SEAT_REMOVED:
		printf("[proto] seat removed\n");
		break;
	case EI_EVENT_DEVICE_ADDED: {
		struct ei_device *d = ei_event_get_device(ev);
		log_device(d, "device added");
		if (ei_device_has_capability(d, EI_DEVICE_CAP_POINTER_ABSOLUTE) && !p->pointer_abs)
			p->pointer_abs = d;
		else if (ei_device_has_capability(d, EI_DEVICE_CAP_POINTER) && !p->pointer)
			p->pointer = d;
		if (ei_device_has_capability(d, EI_DEVICE_CAP_KEYBOARD) && !p->keyboard)
			p->keyboard = d;
		break;
	}
	case EI_EVENT_DEVICE_REMOVED: {
		struct ei_device *d = ei_event_get_device(ev);
		printf("[proto] device removed '%s'\n", ei_device_get_name(d));
		if (d == p->pointer)     { p->pointer = NULL;     p->pointer_ready = false; }
		if (d == p->pointer_abs) { p->pointer_abs = NULL; p->pointer_abs_ready = false; }
		if (d == p->keyboard)    { p->keyboard = NULL;    p->keyboard_ready = false; }
		break;
	}
	case EI_EVENT_DEVICE_RESUMED: {
		struct ei_device *d = ei_event_get_device(ev);
		log_device(d, "device resumed");
		start_emulating(p, d);
		if (d == p->pointer)     p->pointer_ready = true;
		if (d == p->pointer_abs) p->pointer_abs_ready = true;
		if (d == p->keyboard)    p->keyboard_ready = true;
		break;
	}
	case EI_EVENT_DEVICE_PAUSED:
		printf("[proto] device paused\n");
		break;
	case EI_EVENT_KEYBOARD_MODIFIERS:
		printf("[proto] keyboard modifiers event\n");
		break;
	default:
		break;
	}
}

/* ---------------------------------------------------------------- */
/* Serve mode: long-lived session, commands from stdin                */
/* ---------------------------------------------------------------- */

static const struct { char c; uint32_t code; } ascii_map[] = {
	{'a',30},{'b',48},{'c',46},{'d',32},{'e',18},{'f',33},{'g',34},{'h',35},
	{'i',23},{'j',36},{'k',37},{'l',38},{'m',50},{'n',49},{'o',24},{'p',25},
	{'q',16},{'r',19},{'s',31},{'t',20},{'u',22},{'v',47},{'w',17},{'x',45},
	{'y',21},{'z',44},
	{'0',11},{'1',2},{'2',3},{'3',4},{'4',5},{'5',6},{'6',7},{'7',8},{'8',9},{'9',10},
	{' ',57},{'\n',28},{'\t',15},{'-',12},{'=',13},{'[',26},{']',27},{'\\',43},
	{';',39},{'\'',40},{'`',41},{',',51},{'.',52},{'/',53},
};

static uint32_t char_to_code(char c, bool *shift)
{
	*shift = false;
	if (c >= 'A' && c <= 'Z') { *shift = true; c = c - 'A' + 'a'; }
	for (size_t i = 0; i < sizeof(ascii_map)/sizeof(ascii_map[0]); i++)
		if (ascii_map[i].c == c)
			return ascii_map[i].code;
	return 0;
}

static void serve_type(proto_t *p, struct ei_device *kb, const char *text)
{
	for (const char *t = text; *t; t++) {
		bool shift = false;
		uint32_t code = char_to_code(*t, &shift);
		if (!code) continue;
		if (shift) ei_device_keyboard_key(kb, KEY_LSHIFT, true);
		ei_device_keyboard_key(kb, code, true);
		ei_device_keyboard_key(kb, code, false);
		if (shift) ei_device_keyboard_key(kb, KEY_LSHIFT, false);
	}
	ei_device_frame(kb, ei_now(p->ei));
}

static void serve_circle(proto_t *p, double seconds)
{
	struct ei_device *d = p->pointer;
	if (!d || !p->pointer_ready) { printf("[proto-srv] no pointer for circle\n"); return; }
	uint64_t end = now_ms() + (uint64_t)(seconds * 1000);
	double ang = 0;
	while (now_ms() < end && !p->quit) {
		ang += 0.15;
		ei_device_pointer_motion(d, 6.0 * cos(ang + 1.5708), 6.0 * sin(ang + 1.5708));
		ei_device_frame(d, ei_now(p->ei));
		msleep(16);
	}
}

static void serve_command(proto_t *p, char *line)
{
	char arg[64] = {0};
	double a = 0, b = 0;
	int n = sscanf(line, "%63s %lf %lf", arg, &a, &b);
	uint64_t t = now_ms(); /* absolute monotonic ms since boot */
	printf("[proto-srv] %llu ms cmd: %s\n", (unsigned long long)t, line);
	fflush(stdout);

	bool ptr_ok = (p->pointer && p->pointer_ready) || (p->pointer_abs && p->pointer_abs_ready);
	bool kb_ok = p->keyboard && p->keyboard_ready;
	struct ei_device *ptr = p->pointer ? p->pointer : p->pointer_abs;

	if (!strcmp(arg, "quit")) { p->quit = true; return; }
	if (!ptr_ok && !kb_ok) { printf("[proto-srv] devices not ready, dropping\n"); return; }

	if (!strcmp(arg, "rel") && n >= 3) {
		if (p->pointer && p->pointer_ready) {
			ei_device_pointer_motion(p->pointer, a, b);
			ei_device_frame(p->pointer, ei_now(p->ei));
		}
	} else if (!strcmp(arg, "abs") && n >= 3) {
		if (p->pointer_abs && p->pointer_abs_ready) {
			ei_device_pointer_motion_absolute(p->pointer_abs, a, b);
			ei_device_frame(p->pointer_abs, ei_now(p->ei));
		} else {
			printf("[proto-srv] no absolute pointer\n");
		}
	} else if (!strcmp(arg, "click")) {
		uint32_t btn = (n >= 2) ? (uint32_t)a : BTN_LEFT;
		if (ptr) {
			ei_device_button_button(ptr, btn, true);
			ei_device_button_button(ptr, btn, false);
			ei_device_frame(ptr, ei_now(p->ei));
		}
	} else if (!strcmp(arg, "scroll") && n >= 2) {
		if (ptr) {
			ei_device_scroll_discrete(ptr, 0, (int32_t)a);
			ei_device_frame(ptr, ei_now(p->ei));
		}
	} else if (!strcmp(arg, "key") && n >= 2) {
		bool press = strstr(line, "down") != NULL;
		if (kb_ok) {
			ei_device_keyboard_key(p->keyboard, (uint32_t)a, press);
			ei_device_frame(p->keyboard, ei_now(p->ei));
		}
	} else if (!strcmp(arg, "type")) {
		char *rest = strchr(line, ' ');
		if (rest && kb_ok) serve_type(p, p->keyboard, rest + 1);
	} else if (!strcmp(arg, "hold") && n >= 3) {
		if (kb_ok) {
			ei_device_keyboard_key(p->keyboard, (uint32_t)a, true);
			ei_device_frame(p->keyboard, ei_now(p->ei));
			msleep((unsigned)b);
			ei_device_keyboard_key(p->keyboard, (uint32_t)a, false);
			ei_device_frame(p->keyboard, ei_now(p->ei));
		}
	} else if (!strcmp(arg, "circle") && n >= 2) {
		serve_circle(p, a);
	} else {
		printf("[proto-srv] unknown command: %s\n", line);
	}
}

/* ---------------------------------------------------------------- */
/* Main loop                                                          */
/* ---------------------------------------------------------------- */

static bool devices_ready_for(proto_t *p, const command_t *c)
{
	if (c->kind == CMD_LIST)
		return p->seat != NULL; /* just enumerate */
	if (c->kind == CMD_ABS)
		return p->pointer_abs && p->pointer_abs_ready;
	if (cmd_needs_pointer(c) && !(p->pointer && p->pointer_ready))
		return false;
	if (cmd_needs_keyboard(c) && !(p->keyboard && p->keyboard_ready))
		return false;
	return true;
}

int main(int argc, char **argv)
{
	setvbuf(stdout, NULL, _IOLBF, 0); /* line-buffered: logs must stream when redirected */
	proto_t p = {0};
	command_t cmd = {0};
	uint64_t timeout_s = 60;
	uint64_t keepalive_s = 0;
	const char *type_method = "auto"; /* auto|utf8|keysym */
	(void)type_method;

	/* --- arg parsing --- */
	for (int i = 1; i < argc; i++) {
		const char *a = argv[i];
		#define NEED() do { if (i + 1 >= argc) { fprintf(stderr, "missing arg for %s\n", a); return 2; } } while (0)
		if (!strcmp(a, "--serve"))   { p.serve = true; }
		else if (!strcmp(a, "--list"))            cmd.kind = CMD_LIST;
		else if (!strcmp(a, "--circle"))  { NEED(); cmd.kind = CMD_CIRCLE; cmd.seconds = atof(argv[++i]); }
		else if (!strcmp(a, "--soak"))    { NEED(); cmd.kind = CMD_SOAK;  cmd.seconds = atof(argv[++i]); }
		else if (!strcmp(a, "--click"))   { NEED(); cmd.kind = CMD_CLICK; cmd.button = (uint32_t)strtol(argv[++i], NULL, 0); }
		else if (!strcmp(a, "--type"))    { NEED(); cmd.kind = CMD_TYPE;  cmd.text = argv[++i]; }
		else if (!strcmp(a, "--key"))     { NEED(); cmd.kind = CMD_KEY;
		                                 cmd.keycode = (uint32_t)strtol(argv[++i], NULL, 0);
		                                 NEED(); cmd.key_press = !strcmp(argv[++i], "down"); }
		else if (!strcmp(a, "--hold"))    { NEED(); cmd.kind = CMD_HOLD;  cmd.keycode = (uint32_t)strtol(argv[++i], NULL, 0);
		                                 NEED(); cmd.hold_ms = (uint32_t)atoi(argv[++i]); }
		else if (!strcmp(a, "--scroll"))  { NEED(); cmd.kind = CMD_SCROLL; cmd.scroll_dy = atoi(argv[++i]); }
		else if (!strcmp(a, "--abs"))     { NEED(); cmd.kind = CMD_ABS;   cmd.abs_x = atof(argv[++i]);
		                                 NEED(); cmd.abs_y = atof(argv[++i]); }
		else if (!strcmp(a, "--rel"))     { NEED(); cmd.kind = CMD_REL;   cmd.rel_x = atof(argv[++i]);
		                                 NEED(); cmd.rel_y = atof(argv[++i]); }
		else if (!strcmp(a, "--timeout")) { NEED(); timeout_s = (uint64_t)atol(argv[++i]); }
		else if (!strcmp(a, "--keepalive")) { NEED(); keepalive_s = (uint64_t)atol(argv[++i]); }
		else { fprintf(stderr, "unknown arg: %s\n", a); return 2; }
		#undef NEED
	}
	if (cmd.kind == CMD_LIST && argc == 1 && !p.serve) { fprintf(stderr, "specify a command\n"); return 2; }
	p.cmd = cmd;
	p.timeout_ms = p.serve ? 0 : timeout_s * 1000;
	p.keepalive_ms = keepalive_s * 1000;
	p.start_ms = now_ms();
	p.next_click_ms = p.start_ms + 2000;
	p.next_type_ms = p.start_ms + 5000;

	/* --- portal connection --- */
	p.oeffis = oeffis_new(NULL);
	if (!p.oeffis) { fprintf(stderr, "oeffis_new failed\n"); return 1; }
	printf("[proto] requesting RemoteDesktop session (keyboard+pointer)...\n");
	printf("[proto] NOTE: a permission dialog may appear — please allow it.\n");
	oeffis_create_session(p.oeffis, OEFFIS_DEVICE_KEYBOARD | OEFFIS_DEVICE_POINTER);

	/* --- EIS context created once we have the fd --- */
	int ei_fd = -1;
	struct pollfd pfds[3];
	int nfds = 1;
	pfds[0].fd = oeffis_get_fd(p.oeffis);
	pfds[0].events = POLLIN;
	pfds[1].fd = -1;
	pfds[2].fd = -1;

	if (p.serve) {
		pfds[2].fd = 0; /* stdin */
		pfds[2].events = POLLIN;
		nfds = 3;
		printf("[proto] serve mode: commands from stdin\n");
	}

	bool cmd_executed = false;
	bool animated_done = false;

	while (!p.quit) {
		uint64_t elapsed = now_ms() - p.start_ms;
		if (p.timeout_ms > 0 && elapsed > p.timeout_ms) {
			fprintf(stderr, "[proto] timeout after %llums\n", (unsigned long long)elapsed);
			p.exit_code = 3;
			break;
		}

		for (int i = 0; i < nfds; i++) pfds[i].revents = 0;

		int ret = poll(pfds, nfds, 100);
		if (ret < 0 && errno != EINTR) { perror("poll"); break; }

		/* oeffis events */
		if (pfds[0].revents & POLLIN) {
			oeffis_dispatch(p.oeffis);
			enum oeffis_event_type oe;
			while ((oe = oeffis_get_event(p.oeffis)) != OEFFIS_EVENT_NONE) {
				switch (oe) {
				case OEFFIS_EVENT_CONNECTED_TO_EIS:
					p.eis_fd = oeffis_get_eis_fd(p.oeffis);
					printf("[proto] got EIS fd %d\n", p.eis_fd);
					p.ei = ei_new_sender(NULL);
					if (!p.ei) { fprintf(stderr, "ei_new_sender failed\n"); p.quit = true; p.exit_code = 1; }
					else if (ei_setup_backend_fd(p.ei, p.eis_fd) != 0) {
						fprintf(stderr, "ei_setup_backend_fd failed\n");
						p.quit = true; p.exit_code = 1;
					} else {
						ei_fd = ei_get_fd(p.ei);
						pfds[1].fd = ei_fd;
						pfds[1].events = POLLIN;
						if (nfds < 2) nfds = 2;
						printf("[proto] EIS backend fd=%d registered\n", ei_fd);
					}
					break;
				case OEFFIS_EVENT_CLOSED:
					fprintf(stderr, "[proto] portal closed the session\n");
					p.quit = true; p.exit_code = 4;
					break;
				case OEFFIS_EVENT_DISCONNECTED:
					fprintf(stderr, "[proto] disconnected: %s\n", oeffis_get_error_message(p.oeffis));
					p.quit = true; p.exit_code = 4;
					break;
				default: break;
				}
			}
		}

		/* EIS events */
		if (pfds[1].fd >= 0 && (pfds[1].revents & POLLIN)) {
			ei_dispatch(p.ei);
			struct ei_event *ev;
			while ((ev = ei_get_event(p.ei)) != NULL) {
				handle_ei_event(&p, ev);
				ei_event_unref(ev);
			}
		}

		/* serve mode: read commands from stdin */
		if (p.serve && (pfds[2].revents & POLLIN)) {
			char line[512];
			if (fgets(line, sizeof(line), stdin)) {
				line[strcspn(line, "\n")] = 0;
				if (line[0])
					serve_command(&p, line);
			} else {
				p.quit = true; /* stdin EOF */
			}
		}

		if (p.serve)
			continue;

		/* run one-shot commands once devices are ready */
		if (!cmd_executed && p.cmd.kind != CMD_LIST &&
		    devices_ready_for(&p, &p.cmd)) {
			run_command(&p);
			cmd_executed = true;
			if (p.cmd.kind != CMD_CIRCLE && p.cmd.kind != CMD_SOAK) {
				if (keepalive_s == 0) {
					/* give the server a moment to process, then leave */
					msleep(200);
					p.quit = true;
				}
			}
		}
		if (!cmd_executed && p.cmd.kind == CMD_LIST && devices_ready_for(&p, &p.cmd)) {
			msleep(500); /* let device events arrive */
			run_command(&p);
			cmd_executed = true;
			p.quit = true;
		}

		/* animated commands */
		if ((p.cmd.kind == CMD_CIRCLE || p.cmd.kind == CMD_SOAK) &&
		    devices_ready_for(&p, &p.cmd) && !animated_done) {
			step_animated(&p);
			if (now_ms() - p.start_ms >= (uint64_t)(p.cmd.seconds * 1000)) {
				animated_done = true;
				if (keepalive_s == 0) { msleep(200); p.quit = true; }
			}
		}

		/* keepalive window after command finished */
		if (cmd_executed && p.keepalive_ms > 0 && animated_done &&
		    now_ms() - p.start_ms > (uint64_t)(p.cmd.seconds * 1000) + p.keepalive_ms) {
			p.quit = true;
		}
	}

	/* cleanup */
	if (p.ei) {
		if (p.pointer && p.pointer_ready)     ei_device_stop_emulating(p.pointer);
		if (p.pointer_abs && p.pointer_abs_ready) ei_device_stop_emulating(p.pointer_abs);
		if (p.keyboard && p.keyboard_ready)   ei_device_stop_emulating(p.keyboard);
		ei_disconnect(p.ei);
		ei_unref(p.ei);
	}
	if (p.oeffis) oeffis_unref(p.oeffis);
	printf("[proto] exit code %d\n", p.exit_code);
	return p.exit_code;
}
