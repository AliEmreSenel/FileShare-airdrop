// SPDX-License-Identifier: GPL-2.0
/* mac80211 holds everything back while the radio visits another channel.
 * Let AWDL frames sent through a monitor interface go: they are meant for
 * that channel.
 *
 * It also waits for the card's queues to drain around each visit, and some
 * drivers (rtw89) don't say when they have: that takes 100 ms, longer than
 * the visit. While AWDL is in use, wait for as long as draining takes.
 *
 * And drop those of ours that are from the address of an interface which has
 * just gone down or got another address: mac80211 passes them on as nobody's,
 * which drivers don't expect (rtw89 follows the null pointer). */
#include <linux/delay.h>
#include <linux/kprobes.h>
#include <linux/module.h>
#include <linux/netdevice.h>
#include <net/mac80211.h>

static const u8 awdl[ETH_ALEN] = { 0x00, 0x25, 0x00, 0xff, 0x94, 0x73 };
static unsigned long last;

/* What ieee80211_queue_skb() says when the frame isn't for its queues. */
static noinline notrace bool not_queued(void)
{
	return false;
}

/* And when it's there: it has been dealt with. */
static noinline notrace bool queued(void)
{
	return true;
}

/* Whether mac80211 has a running interface of this address, as it looked for
 * one. It has for all the time that the flags say so and longer, and doesn't
 * let go of it while we're in here (RCU). */
static bool has_owner(const struct net *net, const u8 *addr)
{
	struct net_device *dev;

	for_each_netdev_rcu(net, dev)
		if (dev->ieee80211_ptr &&
		    dev->ieee80211_ptr->iftype != NL80211_IFTYPE_MONITOR &&
		    netif_running(dev) && (READ_ONCE(dev->flags) & IFF_UP) &&
		    ether_addr_equal(dev->dev_addr, addr))
			return true;
	return false;
}

/* In place of ieee80211_flush_queues(), where sleeping is fine. */
static noinline notrace void short_flush(void)
{
	usleep_range(3000, 4000);
}

/* bool ieee80211_queue_skb(local, sdata, sta, skb) */
static int before(struct kprobe *p, struct pt_regs *regs)
{
	struct sk_buff *skb = (void *)regs_get_kernel_argument(regs, 3);
	struct ieee80211_tx_info *info = IEEE80211_SKB_CB(skb);
	struct ieee80211_hdr *hdr = (void *)skb->data;

	if (!(info->flags & IEEE80211_TX_CTL_INJECTED) ||
	    !skb->dev || skb_headlen(skb) < sizeof(struct ieee80211_hdr_3addr) ||
	    !ether_addr_equal(hdr->addr3, awdl))
		return 0;
	if (!strcmp(skb->dev->name, "fsawdl0") &&
	    !has_owner(dev_net(skb->dev), hdr->addr2)) {
		dev_kfree_skb_any(skb);
		instruction_pointer_set(regs, (unsigned long)queued);
		return 1;
	}
	info->flags |= IEEE80211_TX_INTFL_OFFCHAN_TX_OK;
	WRITE_ONCE(last, jiffies);
	instruction_pointer_set(regs, (unsigned long)not_queued);
	return 1;
}
NOKPROBE_SYMBOL(before);

static int before_flush(struct kprobe *p, struct pt_regs *regs)
{
	if (time_after(jiffies, READ_ONCE(last) + HZ))
		return 0;
	instruction_pointer_set(regs, (unsigned long)short_flush);
	return 1;
}
NOKPROBE_SYMBOL(before_flush);

/* Its presence keeps the probe from being optimised into a jump, which
 * couldn't skip the function. */
static void after(struct kprobe *p, struct pt_regs *regs, unsigned long flags)
{
}

static struct kprobe queue = {
	.symbol_name = "mac80211:ieee80211_queue_skb",
	.pre_handler = before,
	.post_handler = after,
};

static struct kprobe flush = {
	.symbol_name = "mac80211:ieee80211_flush_queues",
	.pre_handler = before_flush,
	.post_handler = after,
};

static struct kprobe *probes[] = { &queue, &flush };

static int __init start(void)
{
	last = jiffies - 2 * HZ;
	return register_kprobes(probes, ARRAY_SIZE(probes));
}

static void __exit stop(void)
{
	unregister_kprobes(probes, ARRAY_SIZE(probes));
}

module_init(start);
module_exit(stop);
MODULE_LICENSE("GPL");
MODULE_SOFTDEP("pre: mac80211");
MODULE_DESCRIPTION("Lets AWDL frames out while the Wi-Fi radio visits their channel");
