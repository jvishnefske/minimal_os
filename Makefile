NASM = nasm
CXX = g++
CC = gcc
CXXFLAGS = -std=c++11 -ffreestanding -fno-exceptions -fno-rtti -Wall -Wextra
LDFLAGS = -T linker.ld -nostdlib

.PHONY: all build clean iso format-check tidy lint

all: build

build: image/boot/kern

boot.o: boot.asm
	$(NASM) -f elf32 $< -o $@

kernel.o: main.cc
	$(CXX) $(CXXFLAGS) -m32 -c $< -o $@

image/boot/kern: boot.o kernel.o
	$(CC) -m32 $^ $(LDFLAGS) -o $@

iso: build
	grub-mkrescue image --output=kern.iso

clean:
	rm -f boot.o kernel.o image/boot/kern kern.iso

# Lint (config in .clang-format / .clang-tidy). There is no CMake build, so
# clang-tidy gets the kernel's compile flags directly instead of a
# compile_commands.json.
LINT_SOURCES = main.cc

format-check:
	clang-format --dry-run --Werror $(LINT_SOURCES)

tidy:
	clang-tidy $(LINT_SOURCES) -- $(CXXFLAGS) -m32

lint: format-check tidy
