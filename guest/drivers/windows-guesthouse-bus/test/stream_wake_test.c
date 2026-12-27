/*
 * Copyright 2026 Guesthouse contributors
 * SPDX-License-Identifier: GPL-2.0-only OR MIT
 *
 * The host's bytes and their interrupt arrive just while ghstream.sys parks
 * a read or a write, after its last look at the ring. The request must not
 * stay parked. One that a drain took and that another beat to the bytes or the
 * room has to wait again. And each port is open only to whom it is for.
 * Built and run by build.sh --syntax-check.
 */
#define _DEFAULT_SOURCE	/* usleep with -std=c11 on Linux */
#include "../src/gh_stream_win.c"

#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#define RING 4096u

static struct gh_ring_hdr tx, rx;
static UCHAR tx_data[RING], rx_data[RING], buffer[64];
static GH_STREAM_CHANNEL ch;
static GH_STREAM_SPEC spec = { .ChannelId = GH_STREAM_CH_VDEC };
static pthread_mutex_t io_lock = PTHREAD_MUTEX_INITIALIZER, queue_lock = PTHREAD_MUTEX_INITIALIZER;
static WDFREQUEST parked[2];	/* the reads' queue, the writes' queue */
static volatile int completed;
static ULONG_PTR completed_bytes;
static pthread_t dpc;
static volatile int host_ready;
static int is_write;
static WDFQUEUE came_from;	/* the queue the request was last taken from */
static int beaten;

#define REQUEST ((WDFREQUEST)(uintptr_t)0x10)

VOID NTAPI WdfSpinLockAcquire(WDFSPINLOCK l) { (void)l; pthread_mutex_lock(&io_lock); }
VOID NTAPI WdfSpinLockRelease(WDFSPINLOCK l) { (void)l; pthread_mutex_unlock(&io_lock); }

static void *interrupt(void *arg)
{
	(void)arg;
	GhStreamMsixDpc(&ch, 13);
	return NULL;
}

NTSTATUS NTAPI WdfRequestForwardToIoQueue(WDFREQUEST request, WDFQUEUE queue)
{
	int i = queue == ch.PendingWriteQueue;

	if (came_from == queue)
		return STATUS_INVALID_DEVICE_REQUEST;	/* as the framework does */
	if (host_ready) {
		host_ready = 0;
		if (is_write)
			GhStoreRelease64(&tx.tail, GhReadOnce64(&tx.head));
		else
			GhStoreRelease64(&rx.head, GhReadOnce64(&rx.head) + 32u);
		pthread_create(&dpc, NULL, interrupt, NULL);
		usleep(50000);	/* it has run, or waits for the lock held here */
	}
	pthread_mutex_lock(&queue_lock);
	parked[i] = request;
	pthread_mutex_unlock(&queue_lock);
	return STATUS_SUCCESS;
}

WDFQUEUE NTAPI WdfRequestGetIoQueue(WDFREQUEST request) { (void)request; return came_from; }

NTSTATUS NTAPI WdfRequestRequeue(WDFREQUEST request)
{
	pthread_mutex_lock(&queue_lock);
	parked[came_from == ch.PendingWriteQueue] = request;
	pthread_mutex_unlock(&queue_lock);
	return STATUS_SUCCESS;
}

NTSTATUS NTAPI WdfIoQueueRetrieveNextRequest(WDFQUEUE queue, WDFREQUEST *out)
{
	int i = queue == ch.PendingWriteQueue;

	pthread_mutex_lock(&queue_lock);
	*out = parked[i];
	parked[i] = NULL;
	if (*out)
		came_from = queue;
	pthread_mutex_unlock(&queue_lock);
	return *out ? STATUS_SUCCESS : STATUS_NO_MORE_ENTRIES;
}

VOID NTAPI WdfRequestCompleteWithInformation(WDFREQUEST request, NTSTATUS status, ULONG_PTR info)
{
	(void)request;
	completed += NT_SUCCESS(status) ? 1 : 100;
	completed_bytes = info;
}
VOID NTAPI WdfRequestComplete(WDFREQUEST request, NTSTATUS status) { WdfRequestCompleteWithInformation(request, status, 0); }

NTSTATUS NTAPI WdfRequestRetrieveOutputBuffer(WDFREQUEST r, SIZE_T min, PVOID *buf, SIZE_T *len)
{
	(void)r; (void)min;
	if (beaten) {	/* another request has the bytes, or the room, first */
		beaten = 0;
		if (is_write)
			GhStoreRelease64(&tx.head, GhReadOnce64(&tx.tail) + RING);
		else
			GhStoreRelease64(&rx.tail, GhReadOnce64(&rx.head));
	}
	*buf = buffer;
	*len = sizeof(buffer);
	return STATUS_SUCCESS;
}
NTSTATUS NTAPI WdfRequestRetrieveInputBuffer(WDFREQUEST r, SIZE_T min, PVOID *buf, SIZE_T *len)
{
	return WdfRequestRetrieveOutputBuffer(r, min, buf, len);
}

static void start(int write)
{
	memset(&tx, 0, sizeof(tx));
	memset(&rx, 0, sizeof(rx));
	memset(parked, 0, sizeof(parked));
	completed = 0;
	came_from = NULL;
	is_write = write;
	if (write)
		tx.head = RING;	/* full */
	GhStoreRelease32(GhRingSvcStateU32(&tx, GH_STREAM_STATE_HOST_CONN_OFF), 1u);
	GhStoreRelease32(GhRingSvcStateU32(&rx, GH_STREAM_STATE_HOST_CONN_OFF), 1u);
}

static int check(int write)
{
	int ok;

	start(write);
	host_ready = 1;
	if (write)
		GhStreamProcessWriteRequest(&ch, REQUEST, sizeof(buffer), TRUE);
	else
		GhStreamProcessReadRequest(&ch, REQUEST, sizeof(buffer), TRUE);
	pthread_join(dpc, NULL);
	ok = completed == 1 && !parked[write] && completed_bytes == (write ? sizeof(buffer) : 32u);
	printf("%s: a %s parked while the host answers is woken\n", ok ? "ok" : "FAIL", write ? "write" : "read");
	return ok;
}

static int check_beaten(int write)
{
	int ok;

	start(write);
	parked[write] = REQUEST;
	if (write)
		tx.tail = 64u;
	else
		rx.head = 32u;
	beaten = 1;
	GhStreamMsixDpc(&ch, 13);
	ok = completed == 0 && parked[write] == REQUEST;
	printf("%s: a %s that another one beat waits again\n", ok ? "ok" : "FAIL", write ? "write" : "read");
	return ok;
}

static int check_rights(void)
{
	/* The agent opens these as SYSTEM, and a password can be on their way. */
	static const uint32_t own[] = { GH_STREAM_CH_AGENT, GH_STREAM_CH_DROP, GH_STREAM_CH_SHARE };
	static const uint32_t sessions[] = { GH_STREAM_CH_CLIPBOARD, GH_STREAM_CH_VDEC, GH_STREAM_CH_APPS };
	size_t i;
	int ok = sizeof(own) / sizeof(own[0]) + sizeof(sessions) / sizeof(sessions[0]) == GH_STREAM_CH_COUNT;

	for (i = 0; i < sizeof(own) / sizeof(own[0]); i++)
		ok &= !GhStreamSpecs[own[i]].ForSessions;
	for (i = 0; i < sizeof(sessions) / sizeof(sessions[0]); i++)
		ok &= GhStreamSpecs[sessions[i]].ForSessions;
	printf("%s: only the clipboard, video and app windows are open to who is signed in\n", ok ? "ok" : "FAIL");
	return ok;
}

int main(void)
{
	int ok;

	ch.Spec = &spec;
	ch.IoLock = (WDFSPINLOCK)(uintptr_t)0x40;
	ch.TxHdr = &tx;
	ch.RxHdr = &rx;
	ch.TxData = tx_data;
	ch.RxData = rx_data;
	ch.TxSize = ch.RxSize = RING;
	ch.TxMask = ch.RxMask = RING - 1u;
	ch.PendingReadQueue = (WDFQUEUE)(uintptr_t)0x20;
	ch.PendingWriteQueue = (WDFQUEUE)(uintptr_t)0x30;
	ok = check(0);
	ok &= check(1);
	ok &= check_beaten(0);
	ok &= check_beaten(1);
	ok &= check_rights();
	return !ok;
}
