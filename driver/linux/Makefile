obj-m += vibefuse_usb.o

KVER ?= $(shell uname -r)
KDIR ?= /lib/modules/$(KVER)/build
PWD := $(shell pwd)

# Auto-detect Clang kernels (e.g. CachyOS / Arch Clang+ThinLTO).
LLVM_FLAG := $(shell grep -q '^CONFIG_CC_IS_CLANG=y$$' $(KDIR)/.config 2>/dev/null && echo LLVM=1)

all: modules

modules:
	$(MAKE) -C $(KDIR) M=$(PWD) $(LLVM_FLAG) modules

install: modules
	$(MAKE) -C $(KDIR) M=$(PWD) $(LLVM_FLAG) modules_install
	depmod -a $(KVER)

clean:
	$(MAKE) -C $(KDIR) M=$(PWD) $(LLVM_FLAG) clean
