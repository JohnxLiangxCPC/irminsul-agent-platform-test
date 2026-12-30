export const messages = {
  brand: "Irminsul",
  product: "Portal",
  loading: ["正在確認登入狀態", "請稍候…"],
  login: ["登入工作區", "使用組織帳號，開啟你有權限使用的代理與任務。"],
  unavailable: ["無法連上工作區", "暫時無法確認登入狀態，請稍後重試。"],
  denied: ["沒有工作區權限", "請向組織管理員確認你的存取權限。"],
  logoutFailed: ["無法確認登出", "請重新檢查登入狀態，再確認是否需要登出。"],
  account: "目前的工作區",
  signIn: (name: string) => "使用 " + name + " 登入",
  retry: "重新檢查",
  signOut: "登出",
} as const;
