#include <linux/jiffies.h>
#include <linux/module.h>
#include <linux/wait_bit.h>

#include "virtax.h"

/*
 * Waits until a bit of a word is clear, or the pages are lost, or the task is
 * killed. A fault waits here with its lock dropped, so that its mapping, and
 * with it the file that holds the module, may go meanwhile: the module is held.
 */
void virtax_late_wait(u64 *word, u64 bit, u32 *lost)
{
	__module_get(THIS_MODULE);
	wait_var_event_killable(word, !(smp_load_acquire(word) & bit) || READ_ONCE(*lost));
	module_put(THIS_MODULE);
}

/* The value a waiter looks at was changed before this is called. */
void virtax_late_wake(u64 *var)
{
	smp_mb();
	wake_up_var(var);
}

void virtax_late_wait_asked(u64 *count, u32 ms)
{
	wait_var_event_timeout(count, smp_load_acquire(count) != 0, msecs_to_jiffies(ms));
}
