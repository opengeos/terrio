//! What an HDF4 file holds, from the HDF4 Specification: scientific datasets of the `SD` interface
//! and the older one, raster images, and the groups they are in.

use super::array::Array;
use super::coders::Coder;
use super::element::{Body, CHUNK, Directory, Id, Meta, Record, VDATA, VDATA_BYTES};
use super::source::{Error, Result, Source, format_error};
use super::table::{Vdata, Vgroup, is_little};
use super::values::{Attribute, Type};
use std::collections::{HashMap, HashSet};

const FILE_LABEL: u16 = 100;
const FILE_DESCRIPTION: u16 = 101;
const OBJECT_LABEL: u16 = 104;
const OBJECT_DESCRIPTION: u16 = 105;
const NUMBER: u16 = 106;
const IMAGE_DIMENSIONS: u16 = 300;
const IMAGE: u16 = 302;
const COMPRESSED_IMAGE: u16 = 303;
const IMAGE_GROUP: u16 = 306;
const OLD_DATA_GROUP: u16 = 700;
const DIMENSIONS: u16 = 701;
const DATA: u16 = 702;
const SCALES: u16 = 703;
const LABELS: u16 = 704;
const UNITS: u16 = 705;
const FORMATS: u16 = 706;
const RANGE: u16 = 707;
const COORDINATES: u16 = 708;
const CALIBRATION: u16 = 731;
const FILL: u16 = 732;
const DATA_GROUP: u16 = 720;
const VGROUP: u16 = 1965;

/// Elements that are read whole when the file is opened, if they are there.
const SMALL: [u16; 9] = [FILE_LABEL, FILE_DESCRIPTION, OBJECT_LABEL, OBJECT_DESCRIPTION, LABELS, UNITS, FORMATS, RANGE, COORDINATES];
/// How the class of a table of chunks starts.
const CHUNK_TABLE: &str = "_HDF_CHK_TBL_";
const ATTRIBUTE: &str = "Attr0.0";
/// The group of all images.
const ALL_IMAGES: &str = "RIG0.0";
const MAX_RANK: u16 = 32;
/// Groups inside groups.
const MAX_DEPTH: usize = 64;

/// Which dataset of the file one is, as GDAL counts them: those that can't be read count too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Data(usize),
    Image(usize),
}

/// A dataset or an image.
#[derive(Debug, Clone)]
pub(super) struct Variable {
    pub kind: Kind,
    pub name: String,
    /// The names of the groups it is in and its own.
    pub path: Vec<String>,
    /// In the order of the file. An image's are named `rows`, `columns` and `colours`.
    pub dimensions: Vec<Dimension>,
    pub datatype: Type,
    pub attributes: Vec<Attribute>,
    pub array: Array,
}

#[derive(Debug, Clone)]
pub(super) struct Dimension {
    pub name: String,
    pub len: u64,
}

/// A group, and the group it is in.
#[derive(Debug, Clone, Default)]
struct Group {
    name: String,
    parent: Option<usize>,
    attributes: Vec<Attribute>,
}

/// What a file holds.
#[derive(Debug, Default)]
pub(super) struct Model {
    /// The attributes of the file itself.
    pub attributes: Vec<Attribute>,
    pub variables: Vec<Variable>,
    /// What was left out, and why.
    pub notes: Vec<String>,
    pub directory: Directory,
    groups: Vec<Group>,
}

impl Model {
    pub fn open(src: &dyn Source) -> Result<Self> {
        let meta = Meta::in_blocks(src);
        let mut directory = Directory::read(&meta)?;
        let described = |id: &&Id| {
            let kinds = [NUMBER, IMAGE_DIMENSIONS, IMAGE_GROUP, OLD_DATA_GROUP, DIMENSIONS, DATA_GROUP, CALIBRATION, FILL, VDATA, VGROUP];
            kinds.contains(&id.0) || directory.get(**id).is_some_and(|p| p.special) && id.0 != CHUNK
        };
        meta.prepare(directory.order.iter().filter(described).filter_map(|id| Some(directory.get(*id)?.range())))?;
        let mut builder = Builder::new(&meta, &directory);
        builder.build()?;
        let (mut model, tables) = (builder.model, builder.tables);
        directory.find_tables(&meta, tables.into_values().filter(|t| t.class.starts_with(CHUNK_TABLE)))?;
        model.directory = directory;
        Ok(model)
    }

    /// The attributes of a grid or swath: HDF-EOS keeps them in a group of its own in its group.
    pub fn group_attributes(&self, name: &str) -> &[Attribute] {
        let of = |g: &&Group| {
            matches!(g.name.as_str(), "Grid Attributes" | "Swath Attributes")
                && g.parent.and_then(|p| self.groups.get(p)).is_some_and(|p| p.name == name)
        };
        self.groups.iter().find(of).map(|g| g.attributes.as_slice()).unwrap_or_default()
    }
}

/// What a dataset or an image needs besides its array.
struct Described {
    kind: Kind,
    name: String,
    group: usize,
    datatype: Type,
    big: bool,
    attributes: Vec<Attribute>,
}

struct Builder<'a> {
    meta: &'a Meta<'a>,
    directory: &'a Directory,
    model: Model,
    vgroups: HashMap<u16, Vgroup>,
    tables: HashMap<u16, Vdata>,
    /// The group that each element a Vgroup names is in.
    places: HashMap<Id, usize>,
    /// The size of the dimension each Vgroup of the `SD` interface stands for, when it can grow.
    records: HashMap<u16, u64>,
    /// The variables whose first dimension is one of those.
    growing: Vec<(usize, u16)>,
    /// The groups of data that a dataset was made of.
    made: HashSet<Id>,
    /// Dimensions the file has no name for.
    unnamed: usize,
    /// The datasets so far, with those left out.
    count: usize,
}

/// Whether a class is one that HDF4's interfaces keep their own records in.
fn is_internal(class: &str) -> bool {
    matches!(
        class,
        ATTRIBUTE | "DimVal0.0" | "DimVal0.1" | "CoordVar" | "SDSVar" | "CDF0.0" | "Var0.0" | "Dim0.0" | "UDim0.0" | ALL_IMAGES | "RI0.0"
    ) || class.starts_with("RIATTR0.0")
        || class.starts_with(CHUNK_TABLE)
}

impl<'a> Builder<'a> {
    fn new(meta: &'a Meta<'a>, directory: &'a Directory) -> Self {
        Self {
            meta,
            directory,
            model: Model::default(),
            vgroups: HashMap::new(),
            tables: HashMap::new(),
            places: HashMap::new(),
            records: HashMap::new(),
            growing: Vec::new(),
            made: HashSet::new(),
            unnamed: 0,
            count: 0,
        }
    }

    /// Counts text about to be copied as if it were read again: one long name can be that of many
    /// groups, dimensions and attributes, or in the path of many datasets.
    fn charge(&self, text: &str) -> Result<()> {
        let repeats = |_| {
            Error::Repeats(
                "the records of the file's directory, and the names in them each time they are used, are together far larger than the file"
                    .into(),
            )
        };
        self.meta.charge(text.len() as u64).map_err(repeats)
    }

    /// Goes on without a part of the file that is damaged or not read, and says so.
    fn kept<T>(&mut self, result: Result<T>, what: &str) -> Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error @ (Error::Other(_) | Error::Repeats(_))) => Err(error),
            Err(error) => {
                let note = format!("{what} was left out: {error}");
                self.charge(&note)?;
                self.model.notes.push(note);
                Ok(None)
            }
        }
    }

    fn build(&mut self) -> Result<()> {
        for reference in self.directory.of(VGROUP) {
            let vgroup = self.directory.bytes(self.meta, (VGROUP, reference)).and_then(|b| Vgroup::parse(&b, reference));
            if let Some(mut vgroup) = self.kept(vgroup, &format!("the group {reference}"))? {
                // Older releases gave the group of all images only its name.
                if vgroup.class.is_empty() && vgroup.name == ALL_IMAGES {
                    vgroup.class = ALL_IMAGES.into();
                }
                self.vgroups.insert(reference, vgroup);
            }
        }
        for reference in self.directory.of(VDATA) {
            let table = self.directory.vdata(self.meta, reference);
            if let Some(table) = self.kept(table, &format!("the table {reference}"))? {
                self.tables.insert(reference, table);
            }
        }
        // Everything the rest needs, but for tables of chunks: those are for the reads.
        let small = self.tables.values().filter(|t| is_internal(&t.class) && !t.class.starts_with(CHUNK_TABLE));
        let small = small.filter_map(|t| self.directory.get((VDATA_BYTES, t.reference))).map(|p| p.range());
        let lists = self.directory.lists(self.meta)?;
        let texts =
            self.directory.order.iter().filter(|id| SMALL.contains(&id.0)).filter_map(|id| self.directory.get(*id)).map(|p| p.range());
        self.meta.prepare(small.chain(lists).chain(texts))?;
        self.model.groups.push(Group::default());
        self.groups()?;
        self.datasets()?;
        self.old_datasets()?;
        self.images()?;
        if let Some(root) = self.model.groups.first_mut() {
            self.model.attributes = std::mem::take(&mut root.attributes);
        }
        Ok(())
    }

    /// Makes groups of the Vgroups that aren't records of an interface.
    fn groups(&mut self) -> Result<()> {
        let own = |v: &&Vgroup| !is_internal(&v.class);
        let inside: HashSet<u16> =
            self.vgroups.values().filter(own).flat_map(|v| &v.members).filter(|m| m.0 == VGROUP).map(|m| m.1).collect();
        let order: Vec<u16> = self.directory.of(VGROUP).filter(|r| self.vgroups.get(r).as_ref().is_some_and(own)).collect();
        // Those in no other first; then any that are only in each other.
        let mut left: Vec<(u16, usize, usize)> = order.iter().rev().map(|&r| (r, 0, 0)).collect();
        left.extend(order.iter().rev().filter(|r| !inside.contains(r)).map(|&r| (r, 0, 0)));
        let mut again = 0;
        while let Some((reference, parent, depth)) = left.pop() {
            if self.places.contains_key(&(VGROUP, reference)) {
                again += usize::from(depth > 0);
                continue;
            }
            if depth > MAX_DEPTH {
                return format_error(format!("the file's groups are nested over {MAX_DEPTH} deep"));
            }
            let Some(vgroup) = self.vgroups.get(&reference).cloned() else { continue };
            let name = if vgroup.name.is_empty() { format!("group_{reference}") } else { vgroup.name.clone() };
            self.charge(&name)?;
            let group = self.group(&name, parent);
            self.places.insert((VGROUP, reference), group);
            for id in vgroup.attributes {
                self.group_attribute(group, id.1)?;
            }
            for &id in vgroup.members.iter().rev() {
                match id.0 {
                    VGROUP if self.vgroups.get(&id.1).as_ref().is_some_and(own) => left.push((id.1, group, depth + 1)),
                    // An image is a group of its own records.
                    VGROUP => self.place(id, group, &mut again),
                    VDATA if self.tables.get(&id.1).is_some_and(|t| t.class == ATTRIBUTE) => {}
                    _ => self.place(id, group, &mut again),
                }
            }
            for &(tag, reference) in &vgroup.members {
                if tag == VDATA && self.tables.get(&reference).is_some_and(|t| t.class == ATTRIBUTE) {
                    self.group_attribute(group, reference)?;
                }
            }
        }
        if again > 0 {
            self.model.notes.push(format!("{again} members of groups are in another group too: they are shown in one"));
        }
        Ok(())
    }

    fn place(&mut self, id: Id, group: usize, again: &mut usize) {
        // Both kinds of data group stand for the same dataset.
        let id = if id.0 == OLD_DATA_GROUP { (DATA_GROUP, id.1) } else { id };
        *again += usize::from(*self.places.entry(id).or_insert(group) != group);
    }

    fn group(&mut self, name: &str, parent: usize) -> usize {
        let index = self.model.groups.len();
        self.model.groups.push(Group { name: name.into(), parent: Some(parent), ..Group::default() });
        index
    }

    /// The names of a group and the ones it is in, without the file's own, and that of something in it.
    fn path(&self, group: usize, name: &str) -> Result<Vec<String>> {
        self.charge(name)?;
        let mut out = vec![name.to_owned()];
        let mut group = self.model.groups.get(group);
        // Each is made after the one it is in, so this ends.
        while let Some((g, parent)) = group.and_then(|g| Some((g, g.parent?))) {
            self.charge(&g.name)?;
            out.push(g.name.clone());
            group = self.model.groups.get(parent);
        }
        out.reverse();
        Ok(out)
    }

    fn group_attribute(&mut self, group: usize, table: u16) -> Result<()> {
        let attribute = self.attribute(table)?;
        if let (Some(attribute), Some(group)) = (attribute, self.model.groups.get_mut(group)) {
            group.attributes.push(attribute);
        }
        Ok(())
    }

    /// The attribute a table holds.
    fn attribute(&mut self, reference: u16) -> Result<Option<Attribute>> {
        let Some(table) = self.tables.get(&reference) else { return Ok(None) };
        let read = || {
            let Some(field) = table.fields.first() else { return format_error("it has no values") };
            let Some(datatype) = Type::of(field.number) else {
                return Err(Error::Unsupported(format!("its type is unknown ({})", field.number)));
            };
            // Images name the field, everything else the table.
            let name = if table.class.starts_with("RIATTR") || table.name.starts_with("RIATTR") { &field.name } else { &table.name };
            self.charge(name)?;
            let mut values = Vec::new();
            if table.count > 0 && field.size > 0 {
                let bytes = self.directory.bytes(self.meta, (VDATA_BYTES, reference))?;
                let len = (table.count as usize).saturating_mul(field.size);
                let Some(bytes) = bytes.get(..len) else { return format_error("its values end early") };
                values = bytes.to_vec();
            }
            Ok(Attribute::new(name, datatype, &values, !is_little(field.number)))
        };
        let result = read();
        let name = format!("the attribute \"{}\"", table.name);
        self.kept(result, &name)
    }

    fn number(&self, reference: u16) -> Result<(Type, bool)> {
        let bytes = self.directory.bytes(self.meta, (NUMBER, reference))?;
        let &[_, code, bits, class, ..] = bytes.as_slice() else { return format_error("its type is missing") };
        let Some(datatype) = Type::of(code.into()) else {
            return Err(Error::Unsupported(format!("its type is unknown ({code})")));
        };
        let size = datatype.size();
        if usize::from(bits) != 8 * size {
            return Err(Error::Unsupported(format!("its numbers have {bits} bits")));
        }
        match class {
            // Images have none, and are big-endian.
            0 => Ok((datatype, true)),
            _ if size == 1 => Ok((datatype, true)),
            1 => Ok((datatype, true)),
            4 => Ok((datatype, false)),
            _ => Err(Error::Unsupported(format!("its numbers are in the form of an old machine ({class})"))),
        }
    }

    /// A dataset's shape, and the types of its values and of the scales along its dimensions.
    fn shape(&self, reference: u16) -> Result<(Vec<u64>, Vec<u16>)> {
        let bytes = self.directory.bytes(self.meta, (DIMENSIONS, reference))?;
        let mut record = Record(&bytes);
        let rank = record.u16()?;
        if rank > MAX_RANK {
            return format_error(format!("it has {rank} dimensions"));
        }
        let shape = (0..rank).map(|_| record.u32().map(u64::from)).collect::<Result<_>>()?;
        let mut types = Vec::new();
        while let Ok(id) = record.id() {
            types.push(id.1);
        }
        Ok((shape, types))
    }

    fn unnamed_dimension(&mut self, len: u64) -> Dimension {
        self.unnamed += 1;
        Dimension { name: format!("fakeDim{}", self.unnamed - 1), len }
    }

    fn add(&mut self, described: Described, dimensions: Vec<Dimension>, body: Body) -> Result<()> {
        let Described { kind, name, group, datatype, big, attributes } = described;
        let fill = match &body {
            Body::Chunked(chunked) => chunked.fill.clone(),
            // The file's own fill value when it is of the same type, or else the type's.
            _ => {
                let own = attributes.iter().find(|a| a.name == "_FillValue" && a.datatype == datatype);
                let own = own.and_then(|a| a.bytes.get(..datatype.size())).map(<[u8]>::to_vec);
                let mut fill = own.unwrap_or_else(|| datatype.default_fill());
                if !big {
                    fill.reverse();
                }
                fill
            }
        };
        let shape = dimensions.iter().map(|d| usize::try_from(d.len).unwrap_or(usize::MAX)).collect();
        let array = Array { body, shape, size: datatype.size(), big, fill, turned: false, grows: false };
        let path = self.path(group, &name)?;
        self.model.variables.push(Variable { kind, name, path, dimensions, datatype, attributes, array });
        Ok(())
    }

    /// The datasets of the `SD` interface: a Vgroup for each, and one of them all.
    fn datasets(&mut self) -> Result<()> {
        let roots: Vec<Vgroup> =
            self.directory.of(VGROUP).filter_map(|r| self.vgroups.get(&r)).filter(|v| v.class == "CDF0.0").cloned().collect();
        let mut listed = HashSet::new();
        for root in roots {
            for (tag, reference) in root.members {
                if tag == VDATA && self.tables.get(&reference).is_some_and(|t| t.class == ATTRIBUTE) {
                    self.group_attribute(0, reference)?;
                }
                let vgroup =
                    self.vgroups.get(&reference).filter(|v| tag == VGROUP && v.class == "Var0.0" && listed.insert(reference)).cloned();
                if let Some(vgroup) = vgroup {
                    let index = self.next();
                    let result = self.dataset(&vgroup, index);
                    self.kept(result, &format!("the dataset \"{}\"", vgroup.name))?;
                }
            }
        }
        // All datasets with a dimension that can grow have as many records as the longest.
        for (n, reference) in &self.growing {
            if let (Some(variable), Some(&len)) = (self.model.variables.get_mut(*n), self.records.get(reference))
                && let (Some(dimension), Some(first)) = (variable.dimensions.first_mut(), variable.array.shape.first_mut())
            {
                (dimension.len, *first) = (len, usize::try_from(len).unwrap_or(usize::MAX));
                variable.array.grows = true;
            }
        }
        Ok(())
    }

    /// The number of the next dataset.
    fn next(&mut self) -> usize {
        self.count += 1;
        self.count - 1
    }

    fn dataset(&mut self, vgroup: &Vgroup, index: usize) -> Result<()> {
        if let Some(&(tag, reference)) = vgroup.members.iter().rev().find(|m| m.0 == DATA_GROUP) {
            self.made.insert((tag, reference));
        }
        let member = |tag: u16| vgroup.members.iter().rev().find(|m| m.0 == tag).map(|m| m.1);
        let Some((shape, _)) = member(DIMENSIONS).map(|r| self.shape(r)).transpose()? else {
            return format_error("its dimensions are missing");
        };
        let Some((datatype, big)) = member(NUMBER).map(|r| self.number(r)).transpose()? else {
            return format_error("its type is missing");
        };
        let body = member(DATA).map_or(Ok(Body::Empty), |r| self.directory.resolve(self.meta, (DATA, r)))?;
        let group = member(DATA_GROUP).and_then(|r| self.places.get(&(DATA_GROUP, r))).copied();
        let mut attributes = Vec::new();
        let mut named = Vec::new();
        for &(tag, reference) in &vgroup.members {
            if tag == VDATA && self.tables.get(&reference).is_some_and(|t| t.class == ATTRIBUTE) {
                attributes.extend(self.attribute(reference)?);
            }
            if tag == VGROUP && self.vgroups.get(&reference).is_some_and(|v| v.class == "Dim0.0" || v.class == "UDim0.0") {
                named.push(reference);
            }
        }
        // The values of one record: their number is known from what was written.
        let row = shape.iter().skip(1).fold(datatype.size() as u64, |n, &len| n.saturating_mul(len)).max(1);
        let mut dimensions = Vec::new();
        let mut growing = None;
        for (d, &len) in shape.iter().enumerate() {
            let Some(vgroup) = named.get(d).and_then(|r| self.vgroups.get(r)) else {
                dimensions.push(self.unnamed_dimension(len));
                continue;
            };
            self.charge(&vgroup.name)?;
            let name = vgroup.name.clone();
            let len = if vgroup.class == "UDim0.0" && d == 0 {
                growing = Some(vgroup.reference);
                let records = self.records.entry(vgroup.reference).or_default();
                *records = (*records).max(len).max(body.len() / row);
                *records
            } else {
                len
            };
            dimensions.push(Dimension { name, len });
        }
        let kind = Kind::Data(index);
        let described = Described { kind, name: vgroup.name.clone(), group: group.unwrap_or(0), datatype, big, attributes };
        let n = self.model.variables.len();
        self.add(described, dimensions, body)?;
        self.growing.extend(growing.map(|reference| (n, reference)));
        Ok(())
    }

    /// The datasets of the older interfaces, which have no Vgroups.
    fn old_datasets(&mut self) -> Result<()> {
        let mut order: Vec<u16> = Vec::new();
        for id in self.directory.order.iter().filter(|id| id.0 == DATA_GROUP || id.0 == OLD_DATA_GROUP) {
            if !order.contains(&id.1) && !self.made.contains(&(DATA_GROUP, id.1)) {
                order.push(id.1);
            }
        }
        // The `SD` interface makes a group of each dataset it has, so one it left out is damaged.
        for reference in order {
            let index = self.next();
            let result = self.old_dataset(reference, index);
            self.kept(result, &format!("the dataset {reference}"))?;
        }
        Ok(())
    }

    fn members(&self, id: Id) -> Result<HashMap<u16, u16>> {
        let bytes = self.directory.bytes(self.meta, id)?;
        let mut record = Record(&bytes);
        let mut out = HashMap::new();
        while let Ok((tag, reference)) = record.id() {
            out.insert(tag, reference);
        }
        Ok(out)
    }

    fn old_dataset(&mut self, reference: u16, index: usize) -> Result<()> {
        let tag = if self.directory.get((DATA_GROUP, reference)).is_some() { DATA_GROUP } else { OLD_DATA_GROUP };
        let members = self.members((tag, reference))?;
        let member = |tag: u16| members.get(&tag).map(|&r| (tag, r)).filter(|&id| self.directory.get(id).is_some());
        let bytes = |tag: u16| member(tag).map(|id| self.directory.bytes(self.meta, id)).transpose();
        let Some((_, dimensions)) = member(DIMENSIONS) else { return format_error("its dimensions are missing") };
        let (shape, types) = self.shape(dimensions)?;
        let Some(&number) = types.first() else { return format_error("its type is missing") };
        let (datatype, big) = self.number(number)?;
        let body = member(DATA).map_or(Ok(Body::Empty), |id| self.directory.resolve(self.meta, id))?;
        // Texts for the values, and then for each dimension.
        let mut texts = vec![Vec::new(); shape.len() + 1];
        for (tag, name) in [(LABELS, "long_name"), (UNITS, "units"), (FORMATS, "format")] {
            let list = bytes(tag)?.unwrap_or_default();
            for (part, to) in list.split(|&b| b == 0).zip(&mut texts).filter(|(part, _)| !part.is_empty()) {
                to.push(Attribute::text(name, part));
            }
        }
        let mut attributes = std::mem::take(texts.first_mut().unwrap_or(&mut Vec::new()));
        if let Some(system) = bytes(COORDINATES)? {
            attributes.push(Attribute::text("coordsys", &system));
        }
        if let Some(fill) = bytes(FILL)? {
            attributes.push(Attribute::new("_FillValue", datatype, &fill, big));
        }
        if let Some(range) = bytes(RANGE)?.filter(|r| r.len() == 2 * datatype.size()) {
            // The greatest comes first.
            let (greatest, least) = range.split_at(datatype.size());
            attributes.push(Attribute::new("valid_range", datatype, &[least, greatest].concat(), big));
        }
        if let Some(calibration) = bytes(CALIBRATION)? {
            let names = ["scale_factor", "scale_factor_err", "add_offset", "add_offset_err"];
            for (name, value) in names.into_iter().zip(calibration.as_chunks::<8>().0) {
                attributes.push(Attribute::new(name, Type::F64, value, true));
            }
            attributes.push(Attribute::new("calibrated_nt", Type::I32, calibration.get(32..).unwrap_or_default(), true));
        }
        let group = self.places.get(&(DATA_GROUP, reference)).copied().unwrap_or(0);
        // The library makes a dataset of the scale of each dimension that has one, or a text.
        let scales = member(SCALES).map(|id| self.directory.resolve(self.meta, id)).transpose()?;
        let flags = match &scales {
            Some(Body::Plain(range)) if range.end - range.start >= shape.len() as u64 => {
                self.meta.bytes(range.start, shape.len() as u64)?
            }
            _ => Vec::new(),
        };
        let mut dimensions: Vec<Dimension> = Vec::new();
        for &len in &shape {
            dimensions.push(self.unnamed_dimension(len));
        }
        let name = format!("Data-Set-{reference}");
        let described = Described { kind: Kind::Data(index), name, group, datatype, big, attributes };
        self.add(described, dimensions, body)?;
        self.count +=
            (0..shape.len()).filter(|&d| flags.get(d).is_some_and(|&f| f != 0) || texts.get(d + 1).is_some_and(|t| !t.is_empty())).count();
        Ok(())
    }

    fn images(&mut self) -> Result<()> {
        let mut named = HashSet::new();
        // The images listed, and all the file has: the library's names count those it lists by a
        // name of their own again.
        let (mut index, mut count) = (0, 0);
        let vgroups: Vec<Vgroup> =
            self.directory.of(VGROUP).filter_map(|r| self.vgroups.get(&r)).filter(|v| v.class == "RI0.0").cloned().collect();
        for vgroup in vgroups {
            (index, count) = (index + 1, count + 1);
            named.extend(vgroup.members.iter().copied());
            let mut attributes = Vec::new();
            for &(tag, reference) in vgroup.members.iter().chain(&vgroup.attributes) {
                if tag == VDATA {
                    attributes.extend(self.attribute(reference)?);
                }
            }
            let members = vgroup.members.iter().copied().collect();
            let group = self.places.get(&(VGROUP, vgroup.reference)).copied();
            let group = group.or_else(|| vgroup.members.iter().find_map(|m| self.places.get(m)).copied()).unwrap_or(0);
            let result = self.image(index - 1, &vgroup.name, group, &members, attributes);
            self.kept(result, &format!("the image \"{}\"", vgroup.name))?;
        }
        // What is said of all images is about the file.
        let groups = self.directory.of(VGROUP).filter_map(|r| self.vgroups.get(&r)).filter(|v| v.class == ALL_IMAGES);
        let all: Vec<Id> = groups.flat_map(|v| v.members.iter().chain(&v.attributes)).copied().collect();
        for (_, reference) in all.into_iter().filter(|m| m.0 == VDATA) {
            self.group_attribute(0, reference)?;
        }
        for reference in self.directory.of(IMAGE_GROUP) {
            let members = self.members((IMAGE_GROUP, reference));
            let number = count;
            count += 1;
            let Some(members) = self.kept(members, &format!("the image {reference}"))? else { continue };
            if members.iter().any(|(&tag, &r)| (tag == IMAGE || tag == COMPRESSED_IMAGE) && named.contains(&(tag, r))) {
                continue;
            }
            index += 1;
            let group = self.places.get(&(IMAGE_GROUP, reference)).copied().unwrap_or(0);
            let result = self.image(index - 1, &format!("Raster Image #{number}"), group, &members, Vec::new());
            self.kept(result, &format!("the image {reference}"))?;
        }
        Ok(())
    }

    fn image(&mut self, index: usize, name: &str, group: usize, members: &HashMap<u16, u16>, attributes: Vec<Attribute>) -> Result<()> {
        let Some(&dimensions) = members.get(&IMAGE_DIMENSIONS) else { return format_error("its dimensions are missing") };
        let bytes = self.directory.bytes(self.meta, (IMAGE_DIMENSIONS, dimensions))?;
        let mut record = Record(&bytes);
        let (width, height) = (u64::from(record.u32()?), u64::from(record.u32()?));
        let (_, number) = record.id()?;
        let (bands, interlace) = (u64::from(record.u16()?), record.u16()?);
        let (compression, _) = record.id()?;
        let (datatype, big) = self.number(number)?;
        let id = [IMAGE, COMPRESSED_IMAGE].into_iter().find_map(|tag| members.get(&tag).map(|&r| (tag, r)));
        let mut body = id.map_or(Ok(Body::Empty), |id| self.directory.resolve(self.meta, id))?;
        let size = datatype.size();
        if matches!(body, Body::Plain(_)) {
            let coder = match compression {
                0 | 1 => None,
                11 => Some(Coder::RasterRle),
                12 => Some(Coder::Imcomp(width)),
                13..=16 => Some(Coder::Other("JPEG".into())),
                n => Some(Coder::Other(format!("the unknown coder {n}"))),
            };
            if let Some(coder) = coder {
                let len = [width, height, bands].into_iter().fold(size as u64, u64::saturating_mul);
                body = Body::Compressed { len, coder, stored: Box::new(body) };
            }
        }
        let named = |name: &str, len: u64| Dimension { name: name.into(), len };
        let (rows, columns, colours) = (named("rows", height), named("columns", width), named("colours", bands));
        // Points nobody wrote are what this attribute says, or else zero.
        let point = size.saturating_mul(bands as usize);
        let fill = attributes.iter().find(|a| a.name == "FillValue" && a.datatype == datatype && a.bytes.len() == point);
        let fill =
            fill.map_or_else(|| vec![0; size], |a| if big { a.bytes.clone() } else { Attribute::new("", datatype, &a.bytes, false).bytes });
        let described = Described { kind: Kind::Image(index), name: name.into(), group, datatype, big, attributes };
        if let Body::Chunked(chunked) = &mut body {
            if chunked.shape != [width, height] {
                return format_error("its chunks are of another size");
            }
            // The library goes by what the chunks say here, mostly one byte for all.
            if let &[byte] = chunked.fill.as_slice() {
                chunked.fill = vec![byte; size];
            }
            self.add(described, vec![rows, columns, colours], body)?;
            if let Some(variable) = self.model.variables.last_mut() {
                variable.array.turned = width != height;
            }
            return Ok(());
        }
        // The colours of a point are together, or in rows of one colour, or in whole images of one.
        let dimensions = match interlace {
            _ if matches!(body, Body::Empty) => vec![rows, columns, colours],
            0 => vec![rows, columns, colours],
            1 => vec![rows, colours, columns],
            2 => vec![colours, rows, columns],
            n => return format_error(format!("its colours are in an unknown order ({n})")),
        };
        self.add(described, dimensions, body)?;
        if let Some(variable) = self.model.variables.last_mut() {
            variable.array.fill = fill;
        }
        Ok(())
    }
}
