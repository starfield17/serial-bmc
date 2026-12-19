TOOLCHAIN     ?= gcc
CROSS_COMPILE ?=
TARGET        ?=
SYSROOT       ?=

TARGET_FLAGS  :=

ifeq ($(TOOLCHAIN),llvm)
  CC   := clang
  SIZE := $(shell command -v llvm-size 2>/dev/null || echo size)
  ifneq ($(strip $(TARGET)),)
    TARGET_FLAGS += --target=$(TARGET)
  endif
else ifeq ($(TOOLCHAIN),gcc)
  ifeq ($(origin CC), default)
    CC := $(CROSS_COMPILE)gcc
  endif
  SIZE := $(CROSS_COMPILE)size
else
  $(error Unsupported TOOLCHAIN='$(TOOLCHAIN)' (expected 'gcc' or 'llvm'))
endif

ifneq ($(strip $(SYSROOT)),)
  TARGET_FLAGS += --sysroot=$(SYSROOT)
endif

CFLAGS_COMMON = $(TARGET_FLAGS) -std=c99 -Os -Wall -Wextra -Werror -ffunction-sections -fdata-sections
CFLAGS_FREE   = $(CFLAGS_COMMON) -ffreestanding -fno-builtin -fno-stack-protector
CFLAGS_HOST   = $(CFLAGS_COMMON)
LDFLAGS_HOST  = $(TARGET_FLAGS) -Wl,--gc-sections -s

CLANG         ?= clang
LLVM_SIZE     := $(shell command -v llvm-size 2>/dev/null || echo size)
CFLAGS_LLVM_COMMON = -std=c99 -Os -Wall -Wextra -Werror -ffunction-sections -fdata-sections
CFLAGS_LLVM_FREE   = $(CFLAGS_LLVM_COMMON) -ffreestanding -fno-builtin -fno-stack-protector

.PHONY: all test size check-m32 check-llvm clean

all: sbmc_proto.o sbmc_responder.o sbmc-target-demo sbmc_target_tty

sbmc_proto.o: sbmc_proto.c sbmc_proto.h
	$(CC) $(CFLAGS_FREE) -c $< -o $@

sbmc_responder.o: sbmc_responder.c sbmc_responder.h sbmc_proto.h
	$(CC) $(CFLAGS_FREE) -c $< -o $@

sbmc-target-demo: sbmc_posix_demo.c sbmc_proto.o sbmc_responder.o
	$(CC) $(CFLAGS_HOST) $(LDFLAGS_HOST) -o $@ sbmc_posix_demo.c sbmc_proto.o sbmc_responder.o

sbmc_target_tty: sbmc_posix_demo.c sbmc_proto.o sbmc_responder.o
	$(CC) $(CFLAGS_HOST) -DSBMC_DEFAULT_BANNER='"sbmc-target-tty"' $(LDFLAGS_HOST) -o $@ sbmc_posix_demo.c sbmc_proto.o sbmc_responder.o

test_proto: test_proto.c sbmc_proto.o sbmc_responder.o
	$(CC) $(CFLAGS_HOST) -o $@ test_proto.c sbmc_proto.o sbmc_responder.o

test: test_proto check-m32 size
	./test_proto

check-m32: sbmc_proto.c sbmc_responder.c sbmc_proto.h sbmc_responder.h
	$(CC) -m32 $(CFLAGS_FREE) -c sbmc_proto.c -o sbmc_proto_m32.o
	$(CC) -m32 $(CFLAGS_FREE) -c sbmc_responder.c -o sbmc_responder_m32.o
	$(SIZE) sbmc_proto_m32.o sbmc_responder_m32.o
	rm -f sbmc_proto_m32.o sbmc_responder_m32.o

check-llvm: sbmc_proto.c sbmc_responder.c sbmc_proto.h sbmc_responder.h sbmc_posix_demo.c test_proto.c
	@command -v $(CLANG) >/dev/null 2>&1 || { echo "error: $(CLANG) not found in PATH" >&2; exit 1; }
	@echo "=== [check-llvm] native host build & unit tests ($(CLANG)) ==="
	$(CLANG) $(CFLAGS_LLVM_FREE) -c sbmc_proto.c -o sbmc_proto_llvm.o
	$(CLANG) $(CFLAGS_LLVM_FREE) -c sbmc_responder.c -o sbmc_responder_llvm.o
	$(CLANG) $(CFLAGS_LLVM_COMMON) -DSBMC_DEFAULT_BANNER='"sbmc-target-tty"' -Wl,--gc-sections -s \
		-o sbmc_target_tty_llvm sbmc_posix_demo.c sbmc_proto_llvm.o sbmc_responder_llvm.o
	$(CLANG) $(CFLAGS_LLVM_COMMON) -o test_proto_llvm test_proto.c sbmc_proto_llvm.o sbmc_responder_llvm.o
	$(LLVM_SIZE) sbmc_proto_llvm.o sbmc_responder_llvm.o sbmc_target_tty_llvm
	./test_proto_llvm
	@echo "=== [check-llvm] freestanding -m32 core (<15KB) ==="
	$(CLANG) -m32 $(CFLAGS_LLVM_FREE) -c sbmc_proto.c -o sbmc_proto_m32_llvm.o
	$(CLANG) -m32 $(CFLAGS_LLVM_FREE) -c sbmc_responder.c -o sbmc_responder_m32_llvm.o
	$(LLVM_SIZE) sbmc_proto_m32_llvm.o sbmc_responder_m32_llvm.o
	@total=$$($(LLVM_SIZE) sbmc_proto_m32_llvm.o sbmc_responder_m32_llvm.o | awk 'NR>1 {s+=$$4} END {print s+0}'); \
		echo "clang -m32 freestanding core total = $${total} B (limit 15360 B)"; \
		test "$$total" -lt 15360 || { echo "ERROR: clang -m32 core exceeded 15KB ($${total} B)" >&2; exit 1; }
	@echo "=== [check-llvm] freestanding cross-compile: aarch64-linux-gnu ==="
	$(CLANG) --target=aarch64-linux-gnu $(CFLAGS_LLVM_FREE) -c sbmc_proto.c -o sbmc_proto_aarch64.o
	$(CLANG) --target=aarch64-linux-gnu $(CFLAGS_LLVM_FREE) -c sbmc_responder.c -o sbmc_responder_aarch64.o
	$(LLVM_SIZE) sbmc_proto_aarch64.o sbmc_responder_aarch64.o
	@echo "=== [check-llvm] freestanding cross-compile: riscv64-linux-gnu ==="
	$(CLANG) --target=riscv64-linux-gnu $(CFLAGS_LLVM_FREE) -c sbmc_proto.c -o sbmc_proto_riscv64.o
	$(CLANG) --target=riscv64-linux-gnu $(CFLAGS_LLVM_FREE) -c sbmc_responder.c -o sbmc_responder_riscv64.o
	$(LLVM_SIZE) sbmc_proto_riscv64.o sbmc_responder_riscv64.o
	rm -f sbmc_proto_llvm.o sbmc_responder_llvm.o sbmc_target_tty_llvm test_proto_llvm \
		sbmc_proto_m32_llvm.o sbmc_responder_m32_llvm.o \
		sbmc_proto_aarch64.o sbmc_responder_aarch64.o \
		sbmc_proto_riscv64.o sbmc_responder_riscv64.o

size: all
	$(SIZE) sbmc_proto.o sbmc_responder.o sbmc-target-demo sbmc_target_tty

clean:
	rm -f *.o sbmc-target-demo sbmc_target_tty test_proto \
		sbmc_target_tty_llvm test_proto_llvm
