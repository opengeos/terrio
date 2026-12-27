/* Makes grids.hdf with the HDF-EOS2 library: a grid for each projection terrio reads in another
   way than GDAL or that its readers share, and fields with their dimensions in every order.

   gcc -w make_grids.c -lhdfeos -lgctp -lmfhdf -ldf -ljpeg -lz -lm && ./a.out */
#include <hdf.h>
#include <mfhdf.h>
#include <HdfEosDef.h>

static int16 counted[4000];

static void field(int32 grid, char *name, char *dimensions, int merge) {
    GDdeffield(grid, name, dimensions, DFNT_INT16, merge);
}

static int32 create(int32 file, char *name, float64 left, float64 top, float64 right, float64 bottom) {
    float64 upper[2] = {left, top}, lower[2] = {right, bottom};
    return GDcreate(file, name, 12, 10, upper, lower);
}

int main(void) {
    for (int i = 0; i < 4000; i++) counted[i] = i;
    int32 file = GDopen("grids.hdf", DFACC_CREATE);
    /* The sinusoidal grid of MODIS. */
    float64 sphere[13] = {6371007.181};
    int32 grid = create(file, "MOD Grid", -8895604.157333, 4447802.078667, -7783653.637667, 3335851.559);
    GDdefproj(grid, GCTP_SNSOID, 0, 0, sphere);
    GDdefdim(grid, "Bands", 3);
    GDdefdim(grid, "Angles", 4);
    char *fields[][2] = {{"yx", "YDim,XDim"}, {"xy", "XDim,YDim"}, {"byx", "Bands,YDim,XDim"}, {"yxb", "YDim,XDim,Bands"},
                         {"ybx", "YDim,Bands,XDim"}, {"bayx", "Bands,Angles,YDim,XDim"}, {"y", "YDim"}};
    for (int i = 0; i < 7; i++) field(grid, fields[i][0], fields[i][1], HDFE_NOMERGE);
    /* These three are one dataset in the file. */
    field(grid, "merged a", "YDim,XDim", HDFE_AUTOMERGE);
    field(grid, "merged b", "Bands,YDim,XDim", HDFE_AUTOMERGE);
    field(grid, "merged c", "YDim,XDim", HDFE_AUTOMERGE);
    int16 fill = -7;
    GDsetfillvalue(grid, "yx", &fill);
    for (int i = 0; i < 7; i++) GDwritefield(grid, fields[i][0], NULL, NULL, NULL, counted);
    float32 level = 1.5;
    GDwriteattr(grid, "level", DFNT_FLOAT32, 1, &level);
    GDdetach(grid);
    float64 none[13] = {0}, equal_area[13] = {6370997.0, 0, 0, 0, -100000000.0, 45000000.0};
    grid = create(file, "Degrees", -180000000.0, 90000000.0, 180000000.0, -90000000.0);
    GDdefproj(grid, GCTP_GEO, 0, 0, NULL);
    field(grid, "ll", "YDim,XDim", HDFE_NOMERGE);
    GDwritefield(grid, "ll", NULL, NULL, NULL, counted);
    GDdetach(grid);
    grid = create(file, "Zone 18", 400000.0, 4500000.0, 412000.0, 4490000.0);
    GDdefproj(grid, GCTP_UTM, 18, 12, none);
    field(grid, "u", "YDim,XDim", HDFE_NOMERGE);
    GDwritefield(grid, "u", NULL, NULL, NULL, counted + 1);
    GDdetach(grid);
    grid = create(file, "Equal area", 400000.0, 4500000.0, 412000.0, 4490000.0);
    GDdefproj(grid, GCTP_LAMAZ, 0, 19, equal_area);
    field(grid, "u", "YDim,XDim", HDFE_NOMERGE);
    GDwritefield(grid, "u", NULL, NULL, NULL, counted + 2);
    GDdetach(grid);
    GDclose(file);
    /* What GDAL's names of a band's properties come from. */
    int32 sets = SDstart("grids.hdf", DFACC_RDWR), set = SDselect(sets, SDnametoindex(sets, "yx"));
    float32 scale = 0.1f;
    SDsetattr(set, "scale_factor", DFNT_FLOAT32, 1, &scale);
    SDsetattr(set, "units", DFNT_CHAR8, 1, "K");
    SDsetattr(set, "long_name", DFNT_CHAR8, 11, "Temperature");
    SDendaccess(set);
    set = SDselect(sets, SDnametoindex(sets, "xy"));
    SDsetattr(set, "_FillValue", DFNT_CHAR8, 2, "NA");
    SDendaccess(set);
    /* The library leaves merged fields to be written as the dataset they are. */
    int32 from[3] = {0, 0, 0}, shape[3] = {5, 10, 12};
    set = SDselect(sets, SDnametoindex(sets, "MRGFLD_merged a"));
    SDwritedata(set, from, NULL, shape, counted);
    SDendaccess(set);
    SDend(sets);
    return 0;
}
