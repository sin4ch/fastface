CC      ?= cc
CFLAGS  ?= -O2 -Wall -Wextra -fPIC
LDFLAGS ?= -shared
LIBS    ?= -lpam

# Auto-detect PAM module installation directory across Fedora/RHEL, Debian/Ubuntu, Arch
PAMDIR ?= $(shell \
	if [ -d /usr/lib64/security ]; then echo /usr/lib64/security; \
	elif [ -d /usr/lib/x86_64-linux-gnu/security ]; then echo /usr/lib/x86_64-linux-gnu/security; \
	elif [ -d /lib/x86_64-linux-gnu/security ]; then echo /lib/x86_64-linux-gnu/security; \
	else echo /usr/lib/security; fi)

.PHONY: all install uninstall clean

all: pam_fastface.so

pam_fastface.so: pam_fastface.c
	$(CC) $(CFLAGS) $(LDFLAGS) -o $@ $< $(LIBS)

install: pam_fastface.so
	install -d -m 0755 "$(DESTDIR)$(PAMDIR)"
	install -m 0755 pam_fastface.so "$(DESTDIR)$(PAMDIR)/pam_fastface.so"

uninstall:
	rm -f "$(DESTDIR)$(PAMDIR)/pam_fastface.so"

clean:
	rm -f pam_fastface.so
