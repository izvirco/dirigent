{ dirigent }:
dirigent.withTools {
  crates = [ (dirigent.crate "dirigent_service" { }) ];
  meta = {
    mainProgram = "dirigent_service";
    description = "Dirigent's service on its own, for a remote host";
  };
}
