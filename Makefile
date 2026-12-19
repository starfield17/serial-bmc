.DEFAULT_GOAL := build

PYTHON          ?= python3
TOOLCHAIN       ?= gcc
CROSS_COMPILE   ?=
TARGET          ?=
SYSROOT         ?=
SBMC_UBUNTU_IMG ?=

C99_MAKE_ARGS := TOOLCHAIN=$(TOOLCHAIN)
ifneq ($(strip $(CROSS_COMPILE)),)
  C99_MAKE_ARGS += CROSS_COMPILE=$(CROSS_COMPILE)
endif
ifneq ($(strip $(TARGET)),)
  C99_MAKE_ARGS += TARGET=$(TARGET)
endif
ifneq ($(strip $(SYSROOT)),)
  C99_MAKE_ARGS += SYSROOT=$(SYSROOT)
endif

.PHONY: build build-release clean test fmt check check-llvm demo bisect test-hil-offline

build:
	cargo build --locked
	$(MAKE) -C target-c99 $(C99_MAKE_ARGS) sbmc_target_tty

build-release:
	cargo build --locked --release
	$(MAKE) -C target-c99 $(C99_MAKE_ARGS) sbmc_target_tty

clean:
	cargo clean
	$(MAKE) -C target-c99 clean
	$(MAKE) -C qemu clean

fmt:
	cargo fmt

test:
	cargo test --locked
	$(MAKE) -C target-c99 $(C99_MAKE_ARGS) test size

check:
	cargo fmt --check
	cargo clippy --locked --all-targets -- -D warnings
	$(MAKE) test

check-llvm:
	$(MAKE) -C target-c99 check-llvm

demo: build-release
	$(PYTHON) qemu/run_demo.py

bisect: build-release
	$(PYTHON) qemu/run_bisect.py

test-hil-offline: build-release
	$(PYTHON) qemu/ubuntu_hil/test_extreme_hil.py $(if $(strip $(SBMC_UBUNTU_IMG)),--base-image "$(SBMC_UBUNTU_IMG)",)
