/* Writes the HDF4 files here with HDF4's own library, and what that library reads in them. Built
   with 4.2.16 and HDF-EOS2 2.20 of Ubuntu 24.04 (libhdf4-alt-dev or libhdf4-0-alt, libhdfeos-dev):

   gcc -I/usr/include/hdf -I/usr/include/x86_64-linux-gnu/hdf make_hdf4.c -lhdfeos -lgctp -lmfhdfalt -ldfalt -lm
   ./a.out

   hdf4_data.hdf: every coder, chunked and not, chunks nobody wrote, both byte orders, records that
   grow, scales, a calibration and old-style data. hdf4_tables.hdf: tables, groups and
   images. hdf4_colours.hdf: old images with their colours in each order.
   hdf4_images.hdf: images in chunks and of all kinds of numbers. hdf4_outside.hdf: values in
   hdf4_outside.dat. hdf4_szip.hdf isn't made here: it takes a libhdf4 built with szip.
   eos.hdf: a grid and a swath. */
#include <hdf.h>
#include <mfhdf.h>
#include <HdfEosDef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#define ROWS 11
#define COLUMNS 13
#define ALL (ROWS * COLUMNS)

static const struct { const char *name; int32 type; } TYPES[] = {{"uint8", DFNT_UINT8}, {"int16", DFNT_INT16}, {"float64", DFNT_FLOAT64}};

static void fill(void *to, int32 type, int count) {
    for (int i = 0; i < count; i++) {
        double value = (i * 7919 % 251 - 100) + (i / 3 % 4) * 0.25;
        if (type == DFNT_UINT8) ((uint8 *)to)[i] = i / 5;
        if (type == DFNT_INT16) ((int16 *)to)[i] = value * 100;
        if (type == DFNT_FLOAT64) ((float64 *)to)[i] = value * 1.1;
    }
}

static void data(void) {
    int32 file = SDstart("hdf4_data.hdf", DFACC_CREATE), shape[2] = {ROWS, COLUMNS}, origin[2] = {0, 0};
    char name[64];
    float64 values[ALL];
    const comp_coder_t coders[] = {COMP_CODE_NONE, COMP_CODE_RLE, COMP_CODE_SKPHUFF, COMP_CODE_DEFLATE, COMP_CODE_NBIT};
    const char *names[] = {"plain", "rle", "huffman", "deflate", "nbit"};
    for (int coder = 0; coder < 5; coder++)
        for (int type = 0; type < 3; type++)
            for (int chunked = 0; chunked < 2; chunked++) {
                int32 number = TYPES[type].type | (coder == 0 ? DFNT_LITEND : 0);
                if (coder == 4 && (type == 2 || chunked)) continue;
                snprintf(name, sizeof name, "%s_%s%s", names[coder], TYPES[type].name, chunked ? "_chunked" : "");
                int32 set = SDcreate(file, name, number, 2, shape);
                comp_info info;
                memset(&info, 0, sizeof info);
                if (coder == 2) info.skphuff.skp_size = DFKNTsize(number);
                if (coder == 3) info.deflate.level = 6;
                HDF_CHUNK_DEF chunk;
                memset(&chunk, 0, sizeof chunk);
                chunk.comp.chunk_lengths[0] = 4;
                chunk.comp.chunk_lengths[1] = 5;
                chunk.comp.comp_type = coders[coder];
                chunk.comp.cinfo = info;
                if (chunked) SDsetchunk(set, chunk, coder ? HDF_CHUNK | HDF_COMP : HDF_CHUNK);
                else if (coder == 4) SDsetnbitdataset(set, type ? 13 : 6, type ? 10 : 5, type, 1);
                else if (coder) SDsetcompress(set, coders[coder], &info);
                fill(values, TYPES[type].type, ALL);
                SDwritedata(set, origin, NULL, shape, values);
                SDendaccess(set);
            }
    /* Only some of the chunks. */
    int32 set = SDcreate(file, "holes", DFNT_INT16 | DFNT_LITEND, 2, shape), start[2] = {5, 6}, part[2] = {2, 3};
    HDF_CHUNK_DEF chunk;
    memset(&chunk, 0, sizeof chunk);
    chunk.chunk_lengths[0] = 4;
    chunk.chunk_lengths[1] = 5;
    int16 missing = -28672;
    SDsetfillvalue(set, &missing);
    SDsetchunk(set, chunk, HDF_CHUNK);
    fill(values, DFNT_INT16, 6);
    SDwritedata(set, start, NULL, part, values);
    SDendaccess(set);
    /* Packed as MODIS packs, with scales and names for its dimensions. */
    set = SDcreate(file, "packed", DFNT_INT16, 2, shape);
    SDwritedata(set, origin, NULL, shape, (fill(values, DFNT_INT16, ALL), values));
    float32 scale[COLUMNS];
    for (int i = 0; i < COLUMNS; i++) scale[i] = i * 0.5f;
    SDsetdimname(SDgetdimid(set, 0), "lat");
    SDsetdimname(SDgetdimid(set, 1), "lon");
    SDsetdimscale(SDgetdimid(set, 0), ROWS, DFNT_FLOAT32, scale);
    SDsetdimstrs(SDgetdimid(set, 0), "Latitude", "degrees_north", "F6.2");
    SDsetfillvalue(set, &missing);
    SDsetcal(set, 0.02, 0, 5, 0, DFNT_FLOAT32);
    SDendaccess(set);
    set = SDcreate(file, "never_written", DFNT_UINT16, 2, shape);
    SDendaccess(set);
    /* Records of two datasets grow in turn, so they are in linked blocks. */
    int32 records[2] = {SD_UNLIMITED, COLUMNS}, sets[2];
    for (int k = 0; k < 2; k++) {
        sets[k] = SDcreate(file, k ? "grows_b" : "grows_a", k ? DFNT_FLOAT64 : DFNT_INT16, 2, records);
        SDsetblocksize(sets[k], 60);
    }
    for (int32 row = 0; row < 7; row++)
        for (int k = 0; k < 2; k++) {
            int32 at[2] = {row, 0}, one[2] = {1, COLUMNS};
            fill(values, k ? DFNT_FLOAT64 : DFNT_INT16, COLUMNS);
            SDwritedata(sets[k], at, NULL, one, values);
        }
    SDendaccess(sets[0]);
    SDendaccess(sets[1]);
    SDsetattr(file, "title", DFNT_CHAR8, 5, "small");
    SDend(file);
    DFANputlabel("hdf4_data.hdf", DFTAG_NDG, 2, "a label");
    /* The interface before SD. */
    float32 old[ALL];
    int32 sizes[2] = {ROWS, COLUMNS};
    for (int i = 0; i < ALL; i++) old[i] = i * 0.25f;
    DFSDsetdims(2, sizes);
    DFSDsetNT(DFNT_FLOAT32);
    DFSDsetdatastrs("Old label", "K", "F7.2", "polar");
    DFSDsetdimscale(1, ROWS, scale);
    DFSDsetdimscale(2, COLUMNS, scale);
    DFSDsetdimstrs(2, "Columns", "m", "F5.1");
    DFSDputdata("hdf4_old.hdf", 2, sizes, old);
}

static void tables(void) {
    int32 file = Hopen("hdf4_tables.hdf", DFACC_CREATE, 0);
    Vstart(file);
    int32 group = Vattach(file, -1, "w");
    Vsetname(group, "stations");
    Vsetclass(group, "Ours");
    float32 height = 2.5;
    Vsetattr(group, "height", DFNT_FLOAT32, 1, &height);
    for (int by_field = 0; by_field < 2; by_field++) {
        int32 table = VSattach(file, -1, "w");
        VSsetname(table, by_field ? "by_field" : "by_record");
        VSfdefine(table, "id", DFNT_INT32, 1);
        VSfdefine(table, "place", DFNT_FLOAT64, 3);
        VSfdefine(table, "code", DFNT_CHAR8, 5);
        VSsetinterlace(table, by_field ? NO_INTERLACE : FULL_INTERLACE);
        VSsetfields(table, "id,place,code");
        uint8 rows[33 * 9];
        for (int i = 0; i < 9; i++) {
            int32 id = i * 1000 - 7;
            float64 place[3] = {i * 0.5, -i, 1e10 / (i + 1)};
            char code[6];
            snprintf(code, sizeof code, "S%04d", i);
            memcpy(by_field ? rows + 4 * i : rows + 33 * i, &id, 4);
            memcpy(by_field ? rows + 36 + 24 * i : rows + 33 * i + 4, place, 24);
            memcpy(by_field ? rows + 252 + 5 * i : rows + 33 * i + 28, code, 5);
        }
        VSwrite(table, rows, 9, by_field ? NO_INTERLACE : FULL_INTERLACE);
        VSsetattr(table, 1, "units", DFNT_CHAR8, 6, "metres");
        Vinsert(group, table);
        VSdetach(table);
    }
    Vdetach(group);
    Vend(file);
    uint8 image[3 * ALL];
    for (int i = 0; i < 3 * ALL; i++) image[i] = i;
    int32 images = GRstart(file), size[2] = {COLUMNS, ROWS}, start[2] = {0, 0};
    int32 one = GRcreate(images, "browse", 3, DFNT_UINT8, MFGR_INTERLACE_PIXEL, size);
    GRwriteimage(one, start, NULL, size, image);
    GRendaccess(one);
    GRend(images);
    Hclose(file);
    for (int order = 0; order < 3; order++) {
        DF24setil(order);
        DF24addimage("hdf4_colours.hdf", image, COLUMNS, ROWS);
    }
    memset(image, 7, 40);
    DFR8addimage("hdf4_tables.hdf", image, COLUMNS, ROWS, COMP_RLE);
}

/* Images of every size of number, whole and in chunks, and values in a file beside this one. */
static void images(void) {
    int32 file = Hopen("hdf4_images.hdf", DFACC_CREATE, 0), images = GRstart(file), start[2] = {0, 0};
    GRsetattr(images, "campaign", DFNT_CHAR8, 6, "summer");
    const struct { const char *name; int32 type, bands, size[2]; comp_coder_t coder; int chunked, written; } all[] = {
        {"wide", DFNT_INT16, 3, {13, 9}, COMP_CODE_DEFLATE, 1, 1},  {"high", DFNT_UINT8, 1, {6, 14}, COMP_CODE_NONE, 1, 1},
        {"square", DFNT_FLOAT64, 2, {8, 8}, COMP_CODE_RLE, 1, 1},   {"whole", DFNT_FLOAT64, 1, {13, 9}, COMP_CODE_DEFLATE, 0, 1},
        {"empty", DFNT_INT16, 3, {5, 4}, COMP_CODE_NONE, 0, 0},
    };
    for (int i = 0; i < 5; i++) {
        int32 size[2] = {all[i].size[0], all[i].size[1]};
        int32 image = GRcreate(images, all[i].name, all[i].bands, all[i].type, MFGR_INTERLACE_PIXEL, size);
        int16 missing[3] = {-1, 300, 7};
        if (!all[i].written) GRsetattr(image, "FillValue", DFNT_INT16, 3, missing);
        HDF_CHUNK_DEF chunk;
        memset(&chunk, 0, sizeof chunk);
        chunk.comp.chunk_lengths[0] = 5;
        chunk.comp.chunk_lengths[1] = 3;
        chunk.comp.comp_type = all[i].coder;
        chunk.comp.cinfo.deflate.level = 6;
        if (all[i].chunked) GRsetchunk(image, chunk, all[i].coder ? HDF_CHUNK | HDF_COMP : HDF_CHUNK);
        else if (all[i].coder) GRsetcompress(image, all[i].coder, &chunk.comp.cinfo);
        float64 values[ALL * 3];
        fill(values, all[i].type, size[0] * size[1] * all[i].bands);
        if (all[i].written) GRwriteimage(image, start, NULL, size, values);
        GRendaccess(image);
    }
    GRend(images);
    Hclose(file);
    int32 shape[2] = {3, 4}, sd = SDstart("hdf4_outside.hdf", DFACC_CREATE), set = SDcreate(sd, "outside", DFNT_INT32, 2, shape);
    int32 numbers[12];
    for (int i = 0; i < 12; i++) numbers[i] = i * 100000 - 5;
    SDsetexternalfile(set, "hdf4_outside.dat", 10);
    SDwritedata(set, start, NULL, shape, numbers);
    SDendaccess(set);
    SDend(sd);
}

static void eos(void) {
    int32 file = GDopen("eos.hdf", DFACC_CREATE), tiles[2] = {5, 5};
    float64 upper[2] = {-8895604.157333, 4447802.078667}, lower[2] = {-7783653.637667, 3335851.559}, radius[13] = {6371007.181};
    intn level[5] = {5};
    int32 grid = GDcreate(file, "MOD_Grid", 20, 10, upper, lower);
    GDdefproj(grid, GCTP_SNSOID, 0, -1, radius);
    GDdeforigin(grid, HDFE_GD_UL);
    GDdefcomp(grid, HDFE_COMP_DEFLATE, level);
    GDdeftile(grid, HDFE_TILE, 2, tiles);
    GDdeffield(grid, "NDVI", "YDim,XDim", DFNT_INT16, 0);
    int16 values[200];
    fill(values, DFNT_INT16, 200);
    GDwritefield(grid, "NDVI", NULL, NULL, NULL, values);
    GDdetach(grid);
    GDclose(file);
    file = SWopen("eos.hdf", DFACC_RDWR);
    int32 swath = SWcreate(file, "Swath");
    SWdefdim(swath, "Track", 4);
    SWdefdim(swath, "Lines", 8);
    SWdefdimmap(swath, "Track", "Lines", 1, 2);
    SWdefgeofield(swath, "Time", "Track", DFNT_FLOAT64, 0);
    SWdefdatafield(swath, "Band", "Lines", DFNT_UINT8, 0);
    float64 times[4] = {1, 2.5, 3, 4};
    uint8 band[8] = {9, 8, 7, 6, 5, 4, 3, 2};
    SWwritefield(swath, "Time", NULL, NULL, NULL, times);
    SWwritefield(swath, "Band", NULL, NULL, NULL, band);
    SWdetach(swath);
    SWclose(file);
}

/* The name, shape and FNV-1a hash of what the library reads, as little-endian machines hold it. */
static void line(FILE *to, const char *name, int rank, int32 *shape, const uint8 *bytes, size_t len) {
    uint64_t hash = 0xcbf29ce484222325;
    for (size_t i = 0; i < len; i++) hash = (hash ^ bytes[i]) * 0x100000001b3;
    fprintf(to, "%s\t", name);
    for (int i = 0; i < rank; i++) fprintf(to, i ? ",%d" : "%d", (int)shape[i]);
    fprintf(to, "\t%016llx\n", (unsigned long long)hash);
}

static void expect(const char *name) {
    char path[64], label[H4_MAX_NC_NAME + 1];
    snprintf(path, sizeof path, "%s.tsv", name);
    FILE *to = fopen(path, "w");
    snprintf(path, sizeof path, "%s.hdf", name);
    int32 file = SDstart(path, DFACC_READ), count = 0, attributes;
    SDfileinfo(file, &count, &attributes);
    for (int32 i = 0; i < count; i++) {
        int32 set = SDselect(file, i), rank, shape[H4_MAX_VAR_DIMS], type, start[H4_MAX_VAR_DIMS] = {0};
        SDgetinfo(set, label, &rank, shape, &type, &attributes);
        size_t len = DFKNTsize(type | DFNT_NATIVE);
        for (int d = 0; d < rank; d++) len *= shape[d];
        uint8 *bytes = calloc(len, 1);
        if (SDreaddata(set, start, NULL, shape, bytes) == 0) line(to, label, rank, shape, bytes, len);
        free(bytes);
        SDendaccess(set);
    }
    SDend(file);
    file = Hopen(path, DFACC_READ, 0);
    int32 images = GRstart(file);
    GRfileinfo(images, &count, &attributes);
    for (int32 i = 0; i < count; i++) {
        int32 image = GRselect(images, i), bands, type, order, size[2], start[2] = {0, 0};
        GRgetiminfo(image, label, &bands, &type, &order, size, &attributes);
        int32 shape[3] = {size[1], size[0], bands};
        /* This interface forgets to put the colours of the older images in order: see below. */
        if (bands == 3 && strncmp(label, "Raster", 6) == 0) {
            GRendaccess(image);
            continue;
        }
        size_t len = (size_t)DFKNTsize(type | DFNT_NATIVE) * size[0] * size[1] * bands;
        uint8 *bytes = calloc(len, 1);
        GRreqimageil(image, MFGR_INTERLACE_PIXEL);
        if (GRreadimage(image, start, NULL, size, bytes) == 0) line(to, label, bands == 1 ? 2 : 3, shape, bytes, len);
        free(bytes);
        GRendaccess(image);
    }
    GRend(images);
    Hclose(file);
    int32 width, height;
    intn order;
    DF24restart();
    for (int i = 0; strcmp(name, "hdf4_colours") == 0 && i < 3; i++) {
        uint8 bytes[3 * ALL];
        int32 shape[3] = {ROWS, COLUMNS, 3};
        DF24getdims(path, &width, &height, &order);
        DF24reqil(0);
        if (DF24getimage(path, bytes, COLUMNS, ROWS) != 0) continue;
        snprintf(label, sizeof label, "Raster Image #%d", i);
        line(to, label, 3, shape, bytes, sizeof bytes);
    }
    fclose(to);
}

int main(void) {
    data();
    tables();
    images();
    eos();
    expect("hdf4_data");
    expect("hdf4_old");
    expect("hdf4_tables");
    expect("hdf4_colours");
    expect("hdf4_images");
    expect("eos");
    return 0;
}
