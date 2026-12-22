// SPDX-License-Identifier: GPL-2.0
/*
 * VibeFuse USB control helper for Arturia MiniFuse 1 (1c75:af80).
 *
 * Binds only to the unclaimed DFU interface (interface 3, class 0xFE/0x01/0x01)
 * so snd-usb-audio keeps owning interfaces 0/1/2 without audio interruption.
 * Exposes /dev/vibefuseN with two ioctls for reading device info and sending
 * the vendor/class control requests MiniFuse Control Center uses on interface 0.
 */

#include <linux/cdev.h>
#include <linux/device.h>
#include <linux/fs.h>
#include <linux/ioctl.h>
#include <linux/kref.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/slab.h>
#include <linux/types.h>
#include <linux/uaccess.h>
#include <linux/usb.h>
#include <linux/version.h>

#define VIBEFUSE_VENDOR_ID   0x1c75
#define VIBEFUSE_PRODUCT_ID  0xaf80
#define VIBEFUSE_MAX_MINORS  8
#define VIBEFUSE_MAX_DATA    64
#define VIBEFUSE_CTRL_TIMEOUT_MS 1000

struct vibefuse_info {
	__u16 vendor_id;
	__u16 product_id;
	__u16 bcd_device;
	__u16 reserved;
	char product[64];
	char serial[64];
};

struct vibefuse_ctrl {
	__u8 request_type;
	__u8 request;
	__u16 value;
	__u16 index;
	__u16 length;
	__u8 data[VIBEFUSE_MAX_DATA];
};

#define VIBEFUSE_IOC_MAGIC 'V'
#define VIBEFUSE_IOC_INFO  _IOR(VIBEFUSE_IOC_MAGIC, 1, struct vibefuse_info)
#define VIBEFUSE_IOC_CTRL  _IOWR(VIBEFUSE_IOC_MAGIC, 2, struct vibefuse_ctrl)

struct vibefuse_dev {
	struct kref kref;
	struct mutex lock;
	struct usb_device *udev;
	struct usb_interface *iface;
	struct device *char_dev;
	int minor;
	bool disconnected;
};

static struct class *vibefuse_class;
static dev_t vibefuse_dev_base;
static struct cdev vibefuse_cdev;
static DEFINE_MUTEX(vibefuse_table_lock);
static struct vibefuse_dev *vibefuse_table[VIBEFUSE_MAX_MINORS];

static void vibefuse_delete(struct kref *kref)
{
	struct vibefuse_dev *dev = container_of(kref, struct vibefuse_dev, kref);

	usb_put_dev(dev->udev);
	mutex_destroy(&dev->lock);
	kfree(dev);
}

static int vibefuse_open(struct inode *inode, struct file *file)
{
	int minor = iminor(inode);
	struct vibefuse_dev *dev;

	if (minor < 0 || minor >= VIBEFUSE_MAX_MINORS)
		return -ENODEV;

	mutex_lock(&vibefuse_table_lock);
	dev = vibefuse_table[minor];
	if (dev && !dev->disconnected)
		kref_get(&dev->kref);
	else
		dev = NULL;
	mutex_unlock(&vibefuse_table_lock);

	if (!dev)
		return -ENODEV;

	file->private_data = dev;
	return 0;
}

static int vibefuse_release(struct inode *inode, struct file *file)
{
	struct vibefuse_dev *dev = file->private_data;

	if (dev)
		kref_put(&dev->kref, vibefuse_delete);
	return 0;
}

static bool vibefuse_request_allowed(const struct vibefuse_ctrl *ctrl)
{
	if (ctrl->index != 0 || ctrl->length > VIBEFUSE_MAX_DATA)
		return false;
	if (ctrl->request_type == 0xA1)
		return ctrl->request == 0xA2 || ctrl->request == 0xB2 || ctrl->request == 0xC2;
	if (ctrl->request_type == 0x21)
		return ctrl->request == 0x22 || ctrl->request == 0x03;
	return false;
}

static long vibefuse_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
	struct vibefuse_dev *dev = file->private_data;
	void __user *uarg = (void __user *)arg;

	if (!dev)
		return -ENODEV;

	switch (cmd) {
	case VIBEFUSE_IOC_INFO: {
		struct vibefuse_info info;

		memset(&info, 0, sizeof(info));
		mutex_lock(&dev->lock);
		if (dev->disconnected) {
			mutex_unlock(&dev->lock);
			return -ENODEV;
		}
		info.vendor_id = le16_to_cpu(dev->udev->descriptor.idVendor);
		info.product_id = le16_to_cpu(dev->udev->descriptor.idProduct);
		info.bcd_device = le16_to_cpu(dev->udev->descriptor.bcdDevice);
		if (dev->udev->product)
			strscpy(info.product, dev->udev->product, sizeof(info.product));
		if (dev->udev->serial)
			strscpy(info.serial, dev->udev->serial, sizeof(info.serial));
		mutex_unlock(&dev->lock);

		if (copy_to_user(uarg, &info, sizeof(info)))
			return -EFAULT;
		return 0;
	}
	case VIBEFUSE_IOC_CTRL: {
		struct vibefuse_ctrl ctrl;
		u8 *buf = NULL;
		unsigned int pipe;
		int rc;

		if (copy_from_user(&ctrl, uarg, sizeof(ctrl)))
			return -EFAULT;
		if (!vibefuse_request_allowed(&ctrl))
			return -EINVAL;

		if (ctrl.length > 0) {
			buf = kmalloc(ctrl.length, GFP_KERNEL);
			if (!buf)
				return -ENOMEM;
			if (!(ctrl.request_type & USB_DIR_IN))
				memcpy(buf, ctrl.data, ctrl.length);
		}

		mutex_lock(&dev->lock);
		if (dev->disconnected) {
			mutex_unlock(&dev->lock);
			kfree(buf);
			return -ENODEV;
		}
		pipe = (ctrl.request_type & USB_DIR_IN) ?
			usb_rcvctrlpipe(dev->udev, 0) :
			usb_sndctrlpipe(dev->udev, 0);
		rc = usb_control_msg(dev->udev, pipe, ctrl.request,
				     ctrl.request_type, ctrl.value, ctrl.index,
				     buf, ctrl.length, VIBEFUSE_CTRL_TIMEOUT_MS);
		mutex_unlock(&dev->lock);

		if (rc < 0) {
			kfree(buf);
			return rc;
		}
		if ((ctrl.request_type & USB_DIR_IN) && buf && rc > 0)
			memcpy(ctrl.data, buf, min_t(int, rc, VIBEFUSE_MAX_DATA));
		ctrl.length = (u16)min_t(int, rc, VIBEFUSE_MAX_DATA);
		kfree(buf);

		if (copy_to_user(uarg, &ctrl, sizeof(ctrl)))
			return -EFAULT;
		return 0;
	}
	default:
		return -ENOTTY;
	}
}

static const struct file_operations vibefuse_fops = {
	.owner = THIS_MODULE,
	.open = vibefuse_open,
	.release = vibefuse_release,
	.unlocked_ioctl = vibefuse_ioctl,
	.compat_ioctl = compat_ptr_ioctl,
};

#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 2, 0)
static char *vibefuse_devnode(const struct device *dev, umode_t *mode)
#else
static char *vibefuse_devnode(struct device *dev, umode_t *mode)
#endif
{
	if (mode)
		*mode = 0660;
	return NULL;
}

static int vibefuse_probe(struct usb_interface *iface,
			  const struct usb_device_id *id)
{
	struct vibefuse_dev *dev;
	int minor = -1;
	int i;

	if (iface->cur_altsetting->desc.bInterfaceNumber != 3)
		return -ENODEV;

	dev = kzalloc(sizeof(*dev), GFP_KERNEL);
	if (!dev)
		return -ENOMEM;

	kref_init(&dev->kref);
	mutex_init(&dev->lock);
	dev->udev = usb_get_dev(interface_to_usbdev(iface));
	dev->iface = iface;

	mutex_lock(&vibefuse_table_lock);
	for (i = 0; i < VIBEFUSE_MAX_MINORS; i++) {
		if (!vibefuse_table[i]) {
			minor = i;
			vibefuse_table[i] = dev;
			break;
		}
	}
	mutex_unlock(&vibefuse_table_lock);

	if (minor < 0) {
		kref_put(&dev->kref, vibefuse_delete);
		return -ENOMEM;
	}

	dev->minor = minor;
	dev->char_dev = device_create(vibefuse_class, &iface->dev,
				      MKDEV(MAJOR(vibefuse_dev_base), minor),
				      NULL, "vibefuse%d", minor);
	if (IS_ERR(dev->char_dev)) {
		int err = PTR_ERR(dev->char_dev);

		dev->char_dev = NULL;
		mutex_lock(&vibefuse_table_lock);
		vibefuse_table[minor] = NULL;
		mutex_unlock(&vibefuse_table_lock);
		kref_put(&dev->kref, vibefuse_delete);
		return err;
	}

	usb_set_intfdata(iface, dev);
	dev_info(&iface->dev, "VibeFuse control device /dev/vibefuse%d ready\n", minor);
	return 0;
}

static void vibefuse_disconnect(struct usb_interface *iface)
{
	struct vibefuse_dev *dev = usb_get_intfdata(iface);

	if (!dev)
		return;

	usb_set_intfdata(iface, NULL);

	mutex_lock(&dev->lock);
	dev->disconnected = true;
	mutex_unlock(&dev->lock);

	mutex_lock(&vibefuse_table_lock);
	if (vibefuse_table[dev->minor] == dev)
		vibefuse_table[dev->minor] = NULL;
	mutex_unlock(&vibefuse_table_lock);

	if (dev->char_dev) {
		device_destroy(vibefuse_class, MKDEV(MAJOR(vibefuse_dev_base), dev->minor));
		dev->char_dev = NULL;
	}

	kref_put(&dev->kref, vibefuse_delete);
}

static const struct usb_device_id vibefuse_id_table[] = {
	{ USB_DEVICE_AND_INTERFACE_INFO(VIBEFUSE_VENDOR_ID, VIBEFUSE_PRODUCT_ID, 0xfe, 0x01, 0x01) },
	{ }
};
MODULE_DEVICE_TABLE(usb, vibefuse_id_table);

static struct usb_driver vibefuse_usb_driver = {
	.name = "vibefuse_usb",
	.probe = vibefuse_probe,
	.disconnect = vibefuse_disconnect,
	.id_table = vibefuse_id_table,
};

static int __init vibefuse_init(void)
{
	int err;

	err = alloc_chrdev_region(&vibefuse_dev_base, 0, VIBEFUSE_MAX_MINORS, "vibefuse");
	if (err)
		return err;

	cdev_init(&vibefuse_cdev, &vibefuse_fops);
	vibefuse_cdev.owner = THIS_MODULE;
	err = cdev_add(&vibefuse_cdev, vibefuse_dev_base, VIBEFUSE_MAX_MINORS);
	if (err)
		goto err_chrdev;

#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 4, 0)
	vibefuse_class = class_create("vibefuse");
#else
	vibefuse_class = class_create(THIS_MODULE, "vibefuse");
#endif
	if (IS_ERR(vibefuse_class)) {
		err = PTR_ERR(vibefuse_class);
		goto err_cdev;
	}
	vibefuse_class->devnode = vibefuse_devnode;

	err = usb_register(&vibefuse_usb_driver);
	if (err)
		goto err_class;

	return 0;

err_class:
	class_destroy(vibefuse_class);
err_cdev:
	cdev_del(&vibefuse_cdev);
err_chrdev:
	unregister_chrdev_region(vibefuse_dev_base, VIBEFUSE_MAX_MINORS);
	return err;
}

static void __exit vibefuse_exit(void)
{
	usb_deregister(&vibefuse_usb_driver);
	class_destroy(vibefuse_class);
	cdev_del(&vibefuse_cdev);
	unregister_chrdev_region(vibefuse_dev_base, VIBEFUSE_MAX_MINORS);
}

module_init(vibefuse_init);
module_exit(vibefuse_exit);

MODULE_LICENSE("GPL");
MODULE_AUTHOR("VibeFuse contributors");
MODULE_DESCRIPTION("USB control helper for Arturia MiniFuse 1");
