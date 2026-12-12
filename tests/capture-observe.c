// SPDX-License-Identifier: GPL-3.0-only
/*
 * capture-observe.c — Mutter InputCapture diagnostic tool.
 *
 * *** WARNING: MUTTER'S INPUT CAPTURE INTERCEPTS INPUT ***
 * When an InputCapture session is active, Mutter forwards events to the
 * capture client and returns CLUTTER_EVENT_STOP (src/core/events.c) — the
 * events are NOT delivered to windows. Running this tool while a session is
 * activated steals keyboard/mouse control from the user for the session's
 * duration. It is a diagnostic/experiment tool ONLY:
 *   - never run it as part of automated test flows by default
 *   - never leave a session activated unattended
 *   - the user loses input control while the barrier-hit activation is live
 *
 * Uses Mutter's org.gnome.Mutter.InputCapture D-Bus API directly (no portal
 * dialog — local user, own machine). Connects to the EIS fd as a libei
 * RECEIVER and logs every input event on the seat.
 *
 * Output format (tab-separated, absolute CLOCK_MONOTONIC ms timestamps):
 *   <ts_ms>\tEVENT\t<device-name>\t<detail>
 *
 * Build: see Makefile (needs libei-1.0, gio-2.0)
 */

#include <gio/gio.h>
#include <libei.h>

#include <errno.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define BUS_NAME    "org.gnome.Mutter.InputCapture"
#define OBJ_PATH    "/org/gnome/Mutter/InputCapture"
#define IFACE_MGR   "org.gnome.Mutter.InputCapture"
#define IFACE_SESS  "org.gnome.Mutter.InputCapture.Session"

/* capability bits (mutter): NONE=1, KEYBOARD=2, POINTER=4, TOUCH=8 */
#define CAP_KEYBOARD_POINTER 6

typedef struct {
	GDBusConnection *bus;
	char *session_path;
	int eis_fd;
	struct ei *ei;
	GUnixFDList *fd_list;
	GVariant *fd_variant;
	FILE *out;
	uint64_t start_ms;
	uint64_t duration_ms;
	volatile bool quit;
	bool have_barrier;
	uint32_t barrier_x1, barrier_y1, barrier_x2, barrier_y2;
	bool bound;
	bool enabled;
	/* device id -> name map (EIS devices arrive as opaque pointers) */
} observer_t;

static uint64_t now_ms(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (uint64_t)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static void log_event(observer_t *o, const char *fmt, ...)
{
	uint64_t ts = now_ms(); /* absolute monotonic ms since boot — aligns with other tools */
	va_list ap;
	fprintf(o->out, "%llu\t", (unsigned long long)ts);
	va_start(ap, fmt);
	vfprintf(o->out, fmt, ap);
	va_end(ap);
	fprintf(o->out, "\n");
	fflush(o->out);
}

static observer_t *g_observer = NULL;

static void on_sigint(int sig)
{
	(void)sig;
	if (g_observer)
		g_observer->quit = true;
}

/* ---------------------------------------------------------------- */

static bool dbus_call_get_fd(observer_t *o)
{
	GError *error = NULL;
	GVariant *res = NULL;
	int fd_idx = -1;
	int fd = -1;

	/* CreateSession(capabilities) -> (session_path) */
	res = g_dbus_connection_call_sync(o->bus, BUS_NAME, OBJ_PATH,
					  IFACE_MGR, "CreateSession",
					  g_variant_new("(u)", CAP_KEYBOARD_POINTER),
					  NULL, G_DBUS_CALL_FLAGS_NONE, -1, NULL,
					  &error);
	if (!res) {
		fprintf(stderr, "[observe] CreateSession failed: %s\n",
			error ? error->message : "?");
		if (error) g_error_free(error);
		return false;
	}
	GVariant *inner = g_variant_get_child_value(res, 0);
	const char *path = g_variant_get_string(inner, NULL);
	o->session_path = g_strdup(path);
	g_variant_unref(inner);
	g_variant_unref(res);
	printf("[observe] mutter input capture session: %s\n", o->session_path);

	/* ConnectToEIS() -> (fd:h) with unix fd list */
	o->fd_list = g_unix_fd_list_new();
	GUnixFDList *out_fd_list = NULL;
	res = g_dbus_connection_call_with_unix_fd_list_sync(
		o->bus, BUS_NAME, o->session_path, IFACE_SESS,
		"ConnectToEIS", NULL, NULL,
		G_DBUS_CALL_FLAGS_NONE, -1, o->fd_list,
		&out_fd_list, NULL, &error);
	if (!res) {
		fprintf(stderr, "[observe] ConnectToEIS failed: %s\n",
			error ? error->message : "?");
		if (error) g_error_free(error);
		return false;
	}
	/* response is (h) — fd index into the returned fd list */
	g_variant_get(res, "(h)", &fd_idx);
	g_variant_unref(res);

	fd = g_unix_fd_list_get(out_fd_list ? out_fd_list : o->fd_list,
				fd_idx, &error);
	if (out_fd_list) g_object_unref(out_fd_list);
	if (fd < 0) {
		fprintf(stderr, "[observe] fd extraction failed: %s\n",
			error ? error->message : "?");
		if (error) g_error_free(error);
		return false;
	}
	o->eis_fd = fd;
	printf("[observe] got EIS capture fd %d\n", fd);
	return true;
}

static const char *dev_name(struct ei_device *d)
{
	const char *n = ei_device_get_name(d);
	return n ? n : "(unnamed)";
}

/*
 * After the libei client bound capabilities: optionally add a small barrier
 * segment, then Enable the session. Mutter activates event forwarding only
 * after the cursor crosses a barrier (InputLeap-style). The orchestrator
 * crosses the barrier programmatically with a virtual absolute pointer move.
 */
static void observer_barrier_and_enable(observer_t *o)
{
	GError *error = NULL;
	GVariant *res;

	if (o->have_barrier) {
		uint32_t serial = 0;
		res = g_dbus_connection_call_sync(o->bus, BUS_NAME, o->session_path,
						  IFACE_SESS, "GetZones", NULL, NULL,
						  G_DBUS_CALL_FLAGS_NONE, -1, NULL, &error);
		if (!res) {
			fprintf(stderr, "[observe] GetZones failed: %s\n",
				error ? error->message : "?");
			g_clear_error(&error);
		} else {
			GVariant *serial_var = g_variant_get_child_value(res, 0);
			g_variant_get(serial_var, "u", &serial);
			g_variant_unref(serial_var);
			g_variant_unref(res);

			res = g_dbus_connection_call_sync(o->bus, BUS_NAME, o->session_path,
							  IFACE_SESS, "AddBarrier",
							  g_variant_new("(u(iiii))", serial,
							    (int)o->barrier_x1, (int)o->barrier_y1,
							    (int)o->barrier_x2, (int)o->barrier_y2),
							  NULL, G_DBUS_CALL_FLAGS_NONE, -1, NULL, &error);
			if (!res) {
				fprintf(stderr, "[observe] AddBarrier failed: %s\n",
					error ? error->message : "?");
				g_clear_error(&error);
			} else {
				g_variant_unref(res);
				printf("[observe] barrier added (%d,%d)-(%d,%d)\n",
				       o->barrier_x1, o->barrier_y1,
				       o->barrier_x2, o->barrier_y2);
			}
		}
	}

	res = g_dbus_connection_call_sync(o->bus, BUS_NAME, o->session_path,
					  IFACE_SESS, "Enable", NULL, NULL,
					  G_DBUS_CALL_FLAGS_NONE, -1, NULL, &error);
	if (!res) {
		fprintf(stderr, "[observe] Enable failed: %s\n",
			error ? error->message : "?");
		g_clear_error(&error);
		return;
	}
	g_variant_unref(res);
	o->enabled = true;
	printf("[observe] enabled; waiting for barrier hit to activate\n");
	fflush(stdout);
}

static void handle_event(observer_t *o, struct ei_event *ev)
{
	enum ei_event_type t = ei_event_get_type(ev);
	struct ei_device *d = ei_event_get_device(ev);

	switch (t) {
	case EI_EVENT_CONNECT:
		log_event(o, "INFO\t-\tEIS receiver connected");
		break;
	case EI_EVENT_DISCONNECT:
		log_event(o, "INFO\t-\tEIS disconnected");
		o->quit = true;
		break;
	case EI_EVENT_SEAT_ADDED: {
		struct ei_seat *seat = ei_event_get_seat(ev);
		log_event(o, "SEAT_ADDED\t%s\t-", ei_seat_get_name(seat));
		if (!o->bound) {
			o->bound = true;
			ei_seat_bind_capabilities(seat,
						  EI_DEVICE_CAP_POINTER,
						  EI_DEVICE_CAP_BUTTON,
						  EI_DEVICE_CAP_SCROLL,
						  EI_DEVICE_CAP_KEYBOARD,
						  NULL);
			printf("[observe] bound pointer+keyboard capabilities\n");
			fflush(stdout);
			observer_barrier_and_enable(o);
		}
		break;
	}
	case EI_EVENT_DEVICE_ADDED:
		if (d)
			log_event(o, "DEVICE_ADDED\t%s\ttype=%d",
				  dev_name(d), (int)ei_device_get_type(d));
		break;
	case EI_EVENT_DEVICE_REMOVED:
		if (d)
			log_event(o, "DEVICE_REMOVED\t%s\t-", dev_name(d));
		break;
	case EI_EVENT_DEVICE_RESUMED:
		if (d)
			log_event(o, "INFO\t%s\tresumed", dev_name(d));
		break;
	case EI_EVENT_DEVICE_PAUSED:
		if (d)
			log_event(o, "INFO\t%s\tpaused", dev_name(d));
		break;
	case EI_EVENT_POINTER_MOTION:
		if (d) {
			double dx = ei_event_pointer_get_dx(ev);
			double dy = ei_event_pointer_get_dy(ev);
			log_event(o, "MOTION\t%s\tdx=%.2f dy=%.2f",
				  dev_name(d), dx, dy);
		}
		break;
	case EI_EVENT_POINTER_MOTION_ABSOLUTE:
		if (d) {
			double x = ei_event_pointer_get_absolute_x(ev);
			double y = ei_event_pointer_get_absolute_y(ev);
			log_event(o, "MOTION_ABS\t%s\tx=%.2f y=%.2f",
				  dev_name(d), x, y);
		}
		break;
	case EI_EVENT_BUTTON_BUTTON:
		if (d) {
			uint32_t button = ei_event_button_get_button(ev);
			bool press = ei_event_button_get_is_press(ev);
			log_event(o, "BUTTON\t%s\tcode=0x%x press=%d",
				  dev_name(d), button, press ? 1 : 0);
		}
		break;
	case EI_EVENT_SCROLL_DELTA:
		if (d) {
			double dx = ei_event_scroll_get_dx(ev);
			double dy = ei_event_scroll_get_dy(ev);
			log_event(o, "SCROLL\t%s\tdx=%.2f dy=%.2f",
				  dev_name(d), dx, dy);
		}
		break;
	case EI_EVENT_SCROLL_DISCRETE:
		if (d) {
			int32_t x = ei_event_scroll_get_discrete_dx(ev);
			int32_t y = ei_event_scroll_get_discrete_dy(ev);
			log_event(o, "SCROLL\t%s\tdiscrete x=%d y=%d",
				  dev_name(d), x, y);
		}
		break;
	case EI_EVENT_KEYBOARD_KEY:
		if (d) {
			uint32_t key = ei_event_keyboard_get_key(ev);
			bool press = ei_event_keyboard_get_key_is_press(ev);
			log_event(o, "KEY\t%s\tcode=%u press=%d",
				  dev_name(d), key, press ? 1 : 0);
		}
		break;
	case EI_EVENT_KEYBOARD_MODIFIERS:
		/* not forwarded by mutter capture; ignore */
		break;
	default:
		break;
	}
}

int main(int argc, char **argv)
{
	setvbuf(stdout, NULL, _IOLBF, 0); /* line-buffered: logs must stream when redirected */
	observer_t o = {0};
	const char *out_path = NULL;
	uint64_t duration_s = 30;
	GError *error = NULL;

	for (int i = 1; i < argc; i++) {
		if (!strcmp(argv[i], "--duration") && i + 1 < argc)
			duration_s = (uint64_t)atol(argv[++i]);
		else if (!strcmp(argv[i], "--out") && i + 1 < argc)
			out_path = argv[++i];
		else if (!strcmp(argv[i], "--barrier") && i + 4 < argc) {
			o.have_barrier = true;
			o.barrier_x1 = (uint32_t)atoi(argv[++i]);
			o.barrier_y1 = (uint32_t)atoi(argv[++i]);
			o.barrier_x2 = (uint32_t)atoi(argv[++i]);
			o.barrier_y2 = (uint32_t)atoi(argv[++i]);
		}
		else {
			fprintf(stderr, "usage: capture-observe [--duration S] [--out FILE] [--barrier x1 y1 x2 y2]\n");
			return 2;
		}
	}

	signal(SIGINT, on_sigint);
	signal(SIGTERM, on_sigint);
	g_observer = &o;

	if (out_path) {
		o.out = fopen(out_path, "w");
		if (!o.out) { perror("fopen"); return 1; }
	} else {
		o.out = stdout;
	}

	o.bus = g_bus_get_sync(G_BUS_TYPE_SESSION, NULL, &error);
	if (!o.bus) {
		fprintf(stderr, "[observe] bus connect failed: %s\n", error->message);
		return 1;
	}

	if (!dbus_call_get_fd(&o))
		return 1;

	/* Enable happens after the libei client binds capabilities (SEAT_ADDED) */

	o.ei = ei_new_receiver(NULL);
	if (!o.ei) { fprintf(stderr, "[observe] ei_new_receiver failed\n"); return 1; }
	if (ei_setup_backend_fd(o.ei, o.eis_fd) != 0) {
		fprintf(stderr, "[observe] ei_setup_backend_fd failed\n");
		return 1;
	}

	o.start_ms = now_ms();
	o.duration_ms = duration_s * 1000;
	int ei_fd = ei_get_fd(o.ei);

	while (!o.quit) {
		uint64_t elapsed = now_ms() - o.start_ms;
		if (elapsed >= o.duration_ms)
			break;

		struct pollfd pfd = { .fd = ei_fd, .events = POLLIN };
		int ret = poll(&pfd, 1, 100);
		if (ret < 0 && errno != EINTR) { perror("poll"); break; }
		if (ret == 0) continue;

		ei_dispatch(o.ei);
		struct ei_event *ev;
		while ((ev = ei_get_event(o.ei)) != NULL) {
			handle_event(&o, ev);
			ei_event_unref(ev);
		}
	}

	/* cleanup */
	log_event(&o, "INFO\t-\tobserver finishing");
	g_dbus_connection_call_sync(o.bus, BUS_NAME, o.session_path, IFACE_SESS,
				    "Disable", NULL, NULL,
				    G_DBUS_CALL_FLAGS_NONE, -1, NULL, NULL);
	g_dbus_connection_call_sync(o.bus, BUS_NAME, o.session_path, IFACE_SESS,
				    "Close", NULL, NULL,
				    G_DBUS_CALL_FLAGS_NONE, -1, NULL, NULL);
	ei_disconnect(o.ei);
	ei_unref(o.ei);
	if (o.fd_list) g_object_unref(o.fd_list);
	g_object_unref(o.bus);
	if (o.out != stdout) fclose(o.out);
	printf("[observe] done\n");
	return 0;
}
