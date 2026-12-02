use std::io;

pub fn raise_open_file_limit() -> io::Result<Option<(u64, u64)>> {
    #[cfg(unix)]
    {
        use rustix::{
            io::Errno,
            process::{Resource, Rlimit, getrlimit, setrlimit},
        };

        let limit = getrlimit(Resource::Nofile);
        let soft = limit.current.unwrap_or(u64::MAX);
        let hard = limit.maximum.unwrap_or(u64::MAX);
        let mut wanted = hard.min(1_024);

        while wanted > soft {
            let raised = Rlimit {
                current: Some(wanted),
                maximum: limit.maximum,
            };

            match setrlimit(Resource::Nofile, raised) {
                Ok(()) => return Ok(Some((soft, wanted))),
                Err(Errno::INVAL) if wanted > soft + 1 => wanted = soft + (wanted - soft) / 2,
                Err(error) => return Err(error.into()),
            }
        }

        Ok(None)
    }

    #[cfg(not(unix))]
    {
        Ok(None)
    }
}
