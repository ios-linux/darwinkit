// tests/arm64/dualbind.c (issue #165): Darwin's IPv4 + IPv6 wildcard binds on one port. On Darwin a [::] socket left at
// IPV6_V6ONLY=0 does not take over a port an IPv4 socket already holds (GCDAsyncSocket's acceptOnPort: binds 0.0.0.0
// then [::]); on Linux it does (EADDRINUSE). Each line is one case; dualbind.expected is the output on macOS. x86Sim
// differs on line 1b only: Darling binds such a [::] IPv6-only (bind.c), so it gets no IPv4 once the IPv4 socket closes.
// Usage: dualbind [base port]   (cases use base .. base+9)
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static int base = 18650;

static int sock(int fam, int type, int reuse)
{
	int s = socket(fam, type, 0), one = 1;
	if (reuse)
		setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
	return s;
}

static int bind4(int s, in_addr_t a, int port)
{
	struct sockaddr_in sa = {.sin_len = sizeof sa, .sin_family = AF_INET, .sin_port = htons(port), .sin_addr.s_addr = htonl(a)};
	return bind(s, (struct sockaddr *)&sa, sizeof sa) ? errno : 0;
}

static int bind6(int s, const struct in6_addr *a, int port)
{
	struct sockaddr_in6 sa = {.sin6_len = sizeof sa, .sin6_family = AF_INET6, .sin6_port = htons(port), .sin6_addr = *a};
	return bind(s, (struct sockaddr *)&sa, sizeof sa) ? errno : 0;
}

static const char *err(int e) { return e ? strerror(e) : "ok"; }

static int v6only(int s)
{
	int v = -1;
	socklen_t l = sizeof v;
	getsockopt(s, IPPROTO_IPV6, IPV6_V6ONLY, &v, &l);
	return v;
}

// Which of the listeners (4, 6) takes a TCP connection to 127.0.0.1 (fam 4) or ::1 (fam 6) on port: "4", "6", "none"
static const char *who(int l4, int l6, int fam, int port)
{
	int c = socket(fam == 4 ? AF_INET : AF_INET6, SOCK_STREAM, 0), r;
	if (fam == 4) {
		struct sockaddr_in sa = {.sin_len = sizeof sa, .sin_family = AF_INET, .sin_port = htons(port), .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
		r = connect(c, (struct sockaddr *)&sa, sizeof sa);
	} else {
		struct sockaddr_in6 sa = {.sin6_len = sizeof sa, .sin6_family = AF_INET6, .sin6_port = htons(port), .sin6_addr = in6addr_loopback};
		r = connect(c, (struct sockaddr *)&sa, sizeof sa);
	}
	const char *w = "none";
	if (r == 0) {
		struct pollfd p[2] = {{.fd = l4, .events = POLLIN}, {.fd = l6, .events = POLLIN}};
		if (poll(p, 2, 2000) > 0) {
			int i = (p[0].revents & POLLIN) ? 0 : 1;
			close(accept(p[i].fd, NULL, NULL));
			w = i ? "6" : "4";
		}
	} else
		w = "refused";
	close(c);
	return w;
}

int main(int argc, char **argv)
{
	if (argc > 1)
		base = atoi(argv[1]);
	int p, a, b, s4, s6;

	// 1: the issue: 0.0.0.0 (SO_REUSEADDR, listening) then [::] (SO_REUSEADDR, V6ONLY default); who gets 127.0.0.1 / ::1
	p = base + 0;
	s4 = sock(AF_INET, SOCK_STREAM, 1); a = bind4(s4, INADDR_ANY, p); listen(s4, 8);
	s6 = sock(AF_INET6, SOCK_STREAM, 1); b = bind6(s6, &in6addr_any, p); listen(s6, 8);
	printf("1 tcp 4-then-6 reuse: bind4 %s bind6 %s v6only %d", err(a), err(b), v6only(s6));
	printf(" 127.0.0.1->%s ::1->%s\n", who(s4, s6, 4, p), who(s4, s6, 6, p));
	close(s4);  // the IPv4 listener goes away: does [::] take IPv4 now?
	printf("1b tcp after close4: 127.0.0.1->%s\n", who(-1, s6, 4, p));
	close(s6);

	// 2: the same without SO_REUSEADDR
	p = base + 1;
	s4 = sock(AF_INET, SOCK_STREAM, 0); a = bind4(s4, INADDR_ANY, p); listen(s4, 8);
	s6 = sock(AF_INET6, SOCK_STREAM, 0); b = bind6(s6, &in6addr_any, p);
	printf("2 tcp 4-then-6 noreuse: bind4 %s bind6 %s\n", err(a), err(b));
	close(s4); close(s6);

	// 3: [::] first (V6ONLY default, listening), then 0.0.0.0
	p = base + 2;
	s6 = sock(AF_INET6, SOCK_STREAM, 1); b = bind6(s6, &in6addr_any, p); listen(s6, 8);
	s4 = sock(AF_INET, SOCK_STREAM, 1); a = bind4(s4, INADDR_ANY, p);
	printf("3 tcp 6-then-4 reuse: bind6 %s bind4 %s\n", err(b), err(a));
	close(s4); close(s6);

	// 4: a lone [::] (V6ONLY default) takes IPv4 clients (v4-mapped); must keep working
	p = base + 3;
	s6 = sock(AF_INET6, SOCK_STREAM, 1); b = bind6(s6, &in6addr_any, p); listen(s6, 8);
	printf("4 tcp lone 6: bind6 %s v6only %d 127.0.0.1->%s\n", err(b), v6only(s6), who(-1, s6, 4, p));
	close(s6);

	// 5: 127.0.0.1 then [::]
	p = base + 4;
	s4 = sock(AF_INET, SOCK_STREAM, 1); a = bind4(s4, INADDR_LOOPBACK, p); listen(s4, 8);
	s6 = sock(AF_INET6, SOCK_STREAM, 1); b = bind6(s6, &in6addr_any, p);
	printf("5 tcp 127-then-6 reuse: bind4 %s bind6 %s\n", err(a), err(b));
	close(s4); close(s6);

	// 6: two [::] sockets (a real IPv6 clash stays EADDRINUSE)
	p = base + 5;
	s4 = sock(AF_INET6, SOCK_STREAM, 1); a = bind6(s4, &in6addr_any, p); listen(s4, 8);
	s6 = sock(AF_INET6, SOCK_STREAM, 1); b = bind6(s6, &in6addr_any, p);
	printf("6 tcp 6-then-6 reuse: bind6 %s bind6 %s v6only %d\n", err(a), err(b), v6only(s6));
	close(s4); close(s6);

	// 7: UDP 0.0.0.0 then [::]
	p = base + 6;
	s4 = sock(AF_INET, SOCK_DGRAM, 1); a = bind4(s4, INADDR_ANY, p);
	s6 = sock(AF_INET6, SOCK_DGRAM, 1); b = bind6(s6, &in6addr_any, p);
	printf("7 udp 4-then-6 reuse: bind4 %s bind6 %s\n", err(a), err(b));
	close(s4); close(s6);

	// 8: explicit IPV6_V6ONLY=0 set by the app, then the issue's order
	p = base + 7;
	s4 = sock(AF_INET, SOCK_STREAM, 1); a = bind4(s4, INADDR_ANY, p); listen(s4, 8);
	s6 = sock(AF_INET6, SOCK_STREAM, 1);
	int zero = 0;
	setsockopt(s6, IPPROTO_IPV6, IPV6_V6ONLY, &zero, sizeof zero);
	b = bind6(s6, &in6addr_any, p);
	printf("8 tcp 4-then-6 v6only=0: bind4 %s bind6 %s v6only %d\n", err(a), err(b), v6only(s6));
	close(s4); close(s6);
	return 0;
}
