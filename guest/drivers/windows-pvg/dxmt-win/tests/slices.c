// SPDX-License-Identifier: MIT
// slices.exe warp|system|dxmt   CopyResource of whole textures with several
// slices. What to expect is worked out here, so each driver is held against
// Direct3D's rules. From dxmt-win, build it with
//   aarch64-w64-mingw32-clang -std=gnu11 -O2 -Wall -Wextra -Werror tests/slices.c -o slices.exe -ld3d12 -ldxgi -ldxguid
#include "../d3d12util.h"

static int failed;

static void result(const char *what, UINT bad, UINT all)
{
	printf("%s %s", bad ? "FAIL" : "ok  ", what);
	printf(bad ? ": %u of %u wrong\n" : "\n", bad, all);
	failed += !!bad;
}

static int texture(struct ctx *c, D3D12_RESOURCE_DIMENSION dim, DXGI_FORMAT f, UINT side, UINT layers, UINT levels,
		   D3D12_RESOURCE_FLAGS flags, D3D12_RESOURCE_STATES state, ID3D12Resource **out)
{
	D3D12_RESOURCE_DESC d = {.Dimension = dim, .Width = side, .Height = side, .DepthOrArraySize = (UINT16)layers,
				 .MipLevels = (UINT16)levels, .Format = f, .SampleDesc = {1, 0}, .Flags = flags};

	CHECK("texture", ID3D12Device_CreateCommittedResource(c->dev, &util_default_heap, 0, &d, state, NULL,
							      &IID_ID3D12Resource, (void **)out));
	return 0;
}

#define PARTS 64
struct layout { D3D12_PLACED_SUBRESOURCE_FOOTPRINT at[PARTS]; UINT rows[PARTS], count; UINT64 width[PARTS], size; };

static struct layout layout(struct ctx *c, ID3D12Resource *r, UINT planes)
{
	struct layout l;
	D3D12_RESOURCE_DESC d = ID3D12Resource_GetDesc(r);

	l.count = d.MipLevels * planes * (d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D ? 1 : d.DepthOrArraySize);
	ID3D12Device_GetCopyableFootprints(c->dev, &d, 0, l.count, 0, l.at, l.rows, l.width, &l.size);
	return l;
}

static void between(ID3D12GraphicsCommandList *list, ID3D12Resource *tex, ID3D12Resource *buf, const struct layout *l, BOOL up)
{
	for (UINT i = 0; i < l->count; i++) {
		D3D12_TEXTURE_COPY_LOCATION t = {.pResource = tex, .Type = D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX, .SubresourceIndex = i};
		D3D12_TEXTURE_COPY_LOCATION b = {.pResource = buf, .Type = D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, .PlacedFootprint = l->at[i]};

		ID3D12GraphicsCommandList_CopyTextureRegion(list, up ? &t : &b, 0, 0, 0, up ? &b : &t, NULL);
	}
}

// Low bytes only, so that every pattern is an ordinary number as a float, too.
static BYTE pattern(UINT part, UINT z, UINT y, UINT x) { return (BYTE)((part * 53 + z * 29 + y * 7 + x * 3) % 61 + 1); }

static int copy(struct ctx *c, const char *what, D3D12_RESOURCE_DIMENSION dim, DXGI_FORMAT f, UINT side, UINT layers,
		UINT levels)
{
	ID3D12Resource *src, *dst, *up, *back;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *list;
	BYTE *p;
	UINT bad = 0, all = 0;

	if (texture(c, dim, f, side, layers, levels, 0, D3D12_RESOURCE_STATE_COPY_DEST, &src) ||
	    texture(c, dim, f, side, layers, levels, 0, D3D12_RESOURCE_STATE_COPY_DEST, &dst))
		return 1;
	struct layout l = layout(c, src, 1);
	if (util_buffer(c, &util_upload_heap, l.size, 0, D3D12_RESOURCE_STATE_GENERIC_READ, &up) ||
	    util_buffer(c, &util_readback_heap, l.size, 0, D3D12_RESOURCE_STATE_COPY_DEST, &back) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &list))
		return 1;
	for (int check = 0; check < 2; check++) {
		CHECK("map", ID3D12Resource_Map(check ? back : up, 0, NULL, (void **)&p));
		for (UINT i = 0; i < l.count; i++)
			for (UINT z = 0; z < l.at[i].Footprint.Depth; z++)
				for (UINT y = 0; y < l.rows[i]; y++)
					for (UINT x = 0; x < l.width[i]; x++) {
						BYTE *b = p + l.at[i].Offset + (UINT64)l.at[i].Footprint.RowPitch * (z * l.rows[i] + y) + x;

						if (!check)
							*b = pattern(i, z, y, x);
						else
							all++, bad += *b != pattern(i, z, y, x);
					}
		ID3D12Resource_Unmap(check ? back : up, 0, NULL);
		if (check)
			break;
		between(list, src, up, &l, TRUE);
		util_transition(list, src, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
		ID3D12GraphicsCommandList_CopyResource(list, dst, src);
		util_transition(list, dst, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
		between(list, dst, back, &l, FALSE);
		if (util_run(c, list))
			return 1;
	}
	result(what, bad, all);
	ID3D12GraphicsCommandList_Release(list);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12Resource_Release(back);
	ID3D12Resource_Release(up);
	ID3D12Resource_Release(dst);
	ID3D12Resource_Release(src);
	return 0;
}

// Three slices, each cleared to a depth and a stencil of its own.
static int depth(struct ctx *c, const char *what)
{
	static const float value[] = {0.25f, 0.5f, 0.75f};
	const DXGI_FORMAT f = DXGI_FORMAT_R32G8X24_TYPELESS;
	const D3D12_RESOURCE_FLAGS ds = D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
	ID3D12Resource *src, *dst, *back;
	ID3D12CommandAllocator *alloc;
	ID3D12GraphicsCommandList *list;
	ID3D12DescriptorHeap *heap;
	D3D12_DESCRIPTOR_HEAP_DESC hd = {.Type = D3D12_DESCRIPTOR_HEAP_TYPE_DSV, .NumDescriptors = 3};
	BYTE *p;
	UINT bad = 0, all = 0;

	if (texture(c, D3D12_RESOURCE_DIMENSION_TEXTURE2D, f, 32, 3, 1, ds, D3D12_RESOURCE_STATE_DEPTH_WRITE, &src) ||
	    texture(c, D3D12_RESOURCE_DIMENSION_TEXTURE2D, f, 32, 3, 1, ds, D3D12_RESOURCE_STATE_COPY_DEST, &dst))
		return 1;
	struct layout l = layout(c, dst, 2);
	if (util_buffer(c, &util_readback_heap, l.size, 0, D3D12_RESOURCE_STATE_COPY_DEST, &back) ||
	    util_list(c, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &list))
		return 1;
	CHECK("heap", ID3D12Device_CreateDescriptorHeap(c->dev, &hd, &IID_ID3D12DescriptorHeap, (void **)&heap));
	D3D12_CPU_DESCRIPTOR_HANDLE cpu = ID3D12DescriptorHeap_GetCPUDescriptorHandleForHeapStart(heap);
	for (UINT i = 0; i < 3; i++, cpu.ptr += ID3D12Device_GetDescriptorHandleIncrementSize(c->dev, hd.Type)) {
		D3D12_DEPTH_STENCIL_VIEW_DESC d = {.Format = DXGI_FORMAT_D32_FLOAT_S8X24_UINT, .ViewDimension = D3D12_DSV_DIMENSION_TEXTURE2DARRAY,
						   .Texture2DArray = {.FirstArraySlice = i, .ArraySize = 1}};

		ID3D12Device_CreateDepthStencilView(c->dev, src, &d, cpu);
		ID3D12GraphicsCommandList_ClearDepthStencilView(list, cpu, D3D12_CLEAR_FLAG_DEPTH | D3D12_CLEAR_FLAG_STENCIL,
								value[i], (UINT8)(40 + i), 0, NULL);
	}
	util_transition(list, src, D3D12_RESOURCE_STATE_DEPTH_WRITE, D3D12_RESOURCE_STATE_COPY_SOURCE);
	ID3D12GraphicsCommandList_CopyResource(list, dst, src);
	util_transition(list, dst, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
	between(list, dst, back, &l, FALSE);
	if (util_run(c, list))
		return 1;
	CHECK("map", ID3D12Resource_Map(back, 0, NULL, (void **)&p));
	for (UINT i = 0; i < l.count; i++)
		for (UINT y = 0; y < 32; y++)
			for (UINT x = 0; x < 32; x++, all++) {
				const BYTE *row = p + l.at[i].Offset + (UINT64)l.at[i].Footprint.RowPitch * y;

				bad += i < 3 ? ((const float *)row)[x] != value[i] : row[x] != 40 + i - 3;
			}
	ID3D12Resource_Unmap(back, 0, NULL);
	result(what, bad, all);
	ID3D12GraphicsCommandList_Release(list);
	ID3D12CommandAllocator_Release(alloc);
	ID3D12DescriptorHeap_Release(heap);
	ID3D12Resource_Release(back);
	ID3D12Resource_Release(dst);
	ID3D12Resource_Release(src);
	return 0;
}

int main(int argc, char **argv)
{
	const D3D12_RESOURCE_DIMENSION flat = D3D12_RESOURCE_DIMENSION_TEXTURE2D, deep = D3D12_RESOURCE_DIMENSION_TEXTURE3D;
	const DXGI_FORMAT rgba = DXGI_FORMAT_R8G8B8A8_UNORM;
	struct ctx c;

	if (argc != 2 || util_open(argv[1], D3D_FEATURE_LEVEL_11_0, &c))
		return 1;
	if (copy(&c, "one slice, 5 levels", flat, rgba, 64, 1, 5) || copy(&c, "5 slices, 4 levels", flat, rgba, 64, 5, 4) ||
	    copy(&c, "a cube, 6 levels", flat, rgba, 32, 6, 6) || copy(&c, "a volume, 4 levels", deep, rgba, 16, 12, 4) ||
	    copy(&c, "BC1, 3 slices, 5 levels", flat, DXGI_FORMAT_BC1_UNORM, 64, 3, 5) ||
	    depth(&c, "depth with stencil, 3 slices")) {
		puts("slices: FAIL, a step did not run");
		return 1;
	}
	printf("slices: %s\n", failed ? "FAIL" : "PASS");
	return failed != 0;
}
