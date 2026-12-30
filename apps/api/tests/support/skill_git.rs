use sqlx::PgPool;
use std::{fs, path::PathBuf, process::Command};

pub struct Repository(PathBuf);

impl Drop for Repository {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Repository {
    pub fn new() -> Self {
        let dir = Command::new("mktemp").arg("-d").output().unwrap();
        assert!(dir.status.success());
        let repo = Self(PathBuf::from(
            std::str::from_utf8(&dir.stdout).unwrap().trim(),
        ));
        repo.git(&["init", "-q", "-b", "main"]);
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .current_dir(&self.0)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "fixture command failed");
        String::from_utf8(output.stdout).unwrap().trim().into()
    }

    pub fn commit(&self, input: &str, mode: &str) -> String {
        fs::write(self.0.join("skill.json"), input).unwrap();
        let blob = self.git(&["hash-object", "-w", "skill.json"]);
        self.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            mode,
            &blob,
            "skill.json",
        ]);
        self.git(&["commit", "--allow-empty", "-qm", "fixture"]);
        self.git(&["rev-parse", "HEAD"])
    }

    pub fn dirty(&self) {
        fs::write(self.0.join("skill.json"), "uncommitted").unwrap();
    }

    pub async fn register(&self, owner: &PgPool) {
        sqlx::query("INSERT INTO irminsul.skill_git_sources VALUES ('north','review','review',$1)")
            .bind(self.0.join(".git").to_str().unwrap())
            .execute(owner)
            .await
            .unwrap();
    }
}
