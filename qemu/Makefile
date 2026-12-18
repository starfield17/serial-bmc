CC      := gcc
LD      := ld
SIZE    := size

BUILD_DIR := build
CORE_DIR  := ../target-c99
GUEST_DIR := guest

CFLAGS  := -m32 -std=c99 -ffreestanding -fno-pic -fno-pie -fno-stack-protector \
           -fno-asynchronous-unwind-tables -Os -Wall -Wextra -Werror \
           -I$(CORE_DIR)
ASFLAGS := -m32 -ffreestanding -fno-pic -fno-pie
LDFLAGS := -m elf_i386 -T $(GUEST_DIR)/linker.ld -nostdlib --gc-sections

OBJS := $(BUILD_DIR)/boot.o \
        $(BUILD_DIR)/guest.o \
        $(BUILD_DIR)/sbmc_proto.o \
        $(BUILD_DIR)/sbmc_responder.o

ELF := $(BUILD_DIR)/guest.elf

.PHONY: all clean size

all: $(ELF)

$(BUILD_DIR):
	mkdir -p $(BUILD_DIR)

$(BUILD_DIR)/boot.o: $(GUEST_DIR)/boot.S | $(BUILD_DIR)
	$(CC) $(ASFLAGS) -c $< -o $@

$(BUILD_DIR)/guest.o: $(GUEST_DIR)/guest.c $(CORE_DIR)/sbmc_proto.h $(CORE_DIR)/sbmc_responder.h | $(BUILD_DIR)
	$(CC) $(CFLAGS) -ffunction-sections -fdata-sections -c $< -o $@

$(BUILD_DIR)/sbmc_proto.o: $(CORE_DIR)/sbmc_proto.c $(CORE_DIR)/sbmc_proto.h | $(BUILD_DIR)
	$(CC) $(CFLAGS) -ffunction-sections -fdata-sections -c $< -o $@

$(BUILD_DIR)/sbmc_responder.o: $(CORE_DIR)/sbmc_responder.c $(CORE_DIR)/sbmc_responder.h $(CORE_DIR)/sbmc_proto.h | $(BUILD_DIR)
	$(CC) $(CFLAGS) -ffunction-sections -fdata-sections -c $< -o $@

$(ELF): $(OBJS) $(GUEST_DIR)/linker.ld
	$(LD) $(LDFLAGS) $(OBJS) -o $@
	$(SIZE) $@

size: $(ELF)
	$(SIZE) $(ELF)

clean:
	rm -rf $(BUILD_DIR)
