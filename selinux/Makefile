.PHONY: all install uninstall clean

all: fastface.pp

fastface.mod: fastface.te
	checkmodule -M -m -o $@ $<

fastface.pp: fastface.mod fastface.fc
	semodule_package -o $@ -m fastface.mod -f fastface.fc

install: fastface.pp
	semodule -i fastface.pp

uninstall:
	semodule -r fastface || true

clean:
	rm -f fastface.mod fastface.pp
