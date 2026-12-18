CC ?= gcc
CFLAGS_COMMON = -std=c99 -Os -Wall -Wextra -Werror -ffunction-sections -fdata-sections
CFLAGS_FREE   = $(CFLAGS_COMMON) -ffreestanding -fno-builtin -fno-stack-protector
CFLAGS_HOST   = $(CFLAGS_COMMON)
LDFLAGS_HOST  = -Wl,--gc-sections -s

.PHONY: all test size check-m32 clean

all: sbmc_proto.o sbmc_responder.o sbmc-target-demo

sbmc_proto.o: sbmc_proto.c sbmc_proto.h
	$(CC) $(CFLAGS_FREE) -c $< -o $@

sbmc_responder.o: sbmc_responder.c sbmc_responder.h sbmc_proto.h
	$(CC) $(CFLAGS_FREE) -c $< -o $@

sbmc-target-demo: sbmc_posix_demo.c sbmc_proto.o sbmc_responder.o
	$(CC) $(CFLAGS_HOST) $(LDFLAGS_HOST) -o $@ sbmc_posix_demo.c sbmc_proto.o sbmc_responder.o

test_proto: test_proto.c sbmc_proto.o sbmc_responder.o
	$(CC) $(CFLAGS_HOST) -o $@ test_proto.c sbmc_proto.o sbmc_responder.o

test: test_proto check-m32 size
	./test_proto

check-m32: sbmc_proto.c sbmc_responder.c sbmc_proto.h sbmc_responder.h
	$(CC) -m32 $(CFLAGS_FREE) -c sbmc_proto.c -o sbmc_proto_m32.o
	$(CC) -m32 $(CFLAGS_FREE) -c sbmc_responder.c -o sbmc_responder_m32.o
	size sbmc_proto_m32.o sbmc_responder_m32.o
	rm -f sbmc_proto_m32.o sbmc_responder_m32.o

size: all
	size sbmc_proto.o sbmc_responder.o sbmc-target-demo

clean:
	rm -f *.o sbmc-target-demo test_proto
