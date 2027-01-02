//! Reads from a module what it asks the page for and what it gives away: its
//! sections of imports and exports. Nothing else of it is looked at.

const IMPORTS: u8 = 2;
const EXPORTS: u8 = 7;
/// The kind of an import or export that is a function.
const FUNCTION: u8 = 0;

#[derive(Debug, PartialEq, Eq)]
pub struct Import {
    pub module: String,
    pub name: String,
}

/// The imports and the names of the exports. An import that is not a function
/// is an error: the glue gives none.
pub fn sections(wasm: &[u8]) -> Result<(Vec<Import>, Vec<String>), String> {
    let mut all = Bytes(
        wasm.strip_prefix(b"\0asm\x01\0\0\0")
            .ok_or("not a module of WebAssembly")?,
    );
    let (mut imports, mut exports) = (None, None);
    while !all.0.is_empty() {
        let kind = all.byte()?;
        let size = all.number()?;
        let mut section = Bytes(all.take(size)?);
        match kind {
            IMPORTS if imports.is_none() => imports = Some(read_imports(&mut section)?),
            EXPORTS if exports.is_none() => exports = Some(read_exports(&mut section)?),
            IMPORTS | EXPORTS => return Err("the module has a section twice".to_owned()),
            _ => continue,
        }
        if !section.0.is_empty() {
            return Err("the module has more in a section than it says".to_owned());
        }
    }
    Ok((imports.unwrap_or_default(), exports.unwrap_or_default()))
}

fn read_imports(section: &mut Bytes) -> Result<Vec<Import>, String> {
    (0..section.number()?)
        .map(|_| {
            let import = Import {
                module: section.name()?,
                name: section.name()?,
            };
            if section.byte()? != FUNCTION {
                return Err(format!("the import {} is not a function", import.name));
            }
            section.number()?;
            Ok(import)
        })
        .collect()
}

fn read_exports(section: &mut Bytes) -> Result<Vec<String>, String> {
    (0..section.number()?)
        .map(|_| {
            let name = section.name()?;
            section.byte()?;
            section.number()?;
            Ok(name)
        })
        .collect()
}

struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], String> {
        let (taken, rest) = self
            .0
            .split_at_checked(count)
            .ok_or("the module ends too early")?;
        self.0 = rest;
        Ok(taken)
    }

    fn byte(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    /// A number of at most 32 bits, seven in a byte, the lowest first.
    fn number(&mut self) -> Result<usize, String> {
        let mut number = 0_u64;
        for shift in (0..35).step_by(7) {
            let byte = self.byte()?;
            number |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return usize::try_from(number).map_err(|e| e.to_string());
            }
        }
        Err("the module has a number that is too long".to_owned())
    }

    fn name(&mut self) -> Result<String, String> {
        let size = self.number()?;
        String::from_utf8(self.take(size)?.to_vec()).map_err(|e| e.to_string())
    }
}
