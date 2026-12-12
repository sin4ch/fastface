.PHONY: all build rust pam test models install uninstall clean

all: build

build: rust pam

rust:
	cargo build --release

pam:
	$(MAKE) -C pam

test:
	cargo test
	$(MAKE) -C pam clean && $(MAKE) -C pam

models:
	./scripts/download-models.sh /usr/local/share/fastface/models

install:
	sudo ./scripts/install.sh

uninstall:
	sudo ./scripts/uninstall.sh

clean:
	cargo clean
	$(MAKE) -C pam clean
	$(MAKE) -C selinux clean
