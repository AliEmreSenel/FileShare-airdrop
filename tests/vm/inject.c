// inject <monitor> <source mac> <count>: AWDL frames from that address.
// inject <monitor> count <seconds> <source mac>: how many of those are heard.
#include <arpa/inet.h>
#include <linux/if_ether.h>
#include <linux/if_packet.h>
#include <net/if.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>
static void mac(const char *s, unsigned char *m) { sscanf(s, "%hhx:%hhx:%hhx:%hhx:%hhx:%hhx", m, m+1, m+2, m+3, m+4, m+5); }
int main(int n, char **a) {
	int s = socket(AF_PACKET, SOCK_RAW, htons(ETH_P_ALL));
	struct sockaddr_ll at = { .sll_family = AF_PACKET, .sll_protocol = htons(ETH_P_ALL), .sll_ifindex = if_nametoindex(a[1]) };
	if (bind(s, (void *)&at, sizeof at)) { perror("bind"); return 1; }
	unsigned char m[6];
	if (!strcmp(a[2], "count")) {
		mac(a[4], m); int heard = 0; time_t end = time(0) + atoi(a[3]); unsigned char b[4096];
		struct timeval t = { 0, 100000 }; setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &t, sizeof t);
		while (time(0) < end) { int r = recv(s, b, sizeof b, 0); int h = b[2] | b[3] << 8; if (r > h + 24 && !memcmp(b + h + 10, m, 6)) heard++; }
		printf("heard %d\n", heard); return 0;
	}
	mac(a[2], m);
	unsigned char f[8 + 24 + 60] = { 0, 0, 8, 0, 0, 0, 0, 0, 0xd0, 0, 0, 0, 255,255,255,255,255,255 };
	memcpy(f + 18, m, 6); memcpy(f + 24, "\x00\x25\x00\xff\x94\x73", 6); f[32] = 127;
	int sent = 0; for (int i = atoi(a[3]); i--; usleep(2000)) sent += write(s, f, sizeof f) > 0;
	printf("wrote %d\n", sent);
}
