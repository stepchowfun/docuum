#[macro_export]
macro_rules! run_command {
($parts:expr, $($arg:expr),+ $(,)?) => {{
        let executable = &($parts)[0];
        let mut cmd = std::process::Command::new(executable);
        cmd.args(&($parts)[1..]).args([$($arg),+])
            .stderr(std::process::Stdio::inherit());

        let command = std::iter::once(cmd.get_program())
            .chain(cmd.get_args())
            .map(|arg| shell_escape::escape(arg.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ");

        debug!("Running command: {}", command);

        let output = cmd.output();
        debug!("Output: {:?}", output);
        output
    }};
}

#[macro_export]
macro_rules! spawn_command {
($parts:expr, $($arg:expr),+ $(,)?) => {{
        let executable = &($parts)[0];
        let mut cmd = std::process::Command::new(executable);
        cmd.args(&($parts)[1..]).args([$($arg),+])
            .stderr(std::process::Stdio::inherit()).stdout(Stdio::piped());

        let command = std::iter::once(cmd.get_program())
            .chain(cmd.get_args())
            .map(|arg| shell_escape::escape(arg.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ");

        debug!("Running command: {}", command);

        cmd.spawn()
    }};
}
