import {
    BrowserRouter,
    Route,
    Routes
} from "react-router-dom";
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { AuthProvider } from "./context/AuthContext";
import ProtectedRoute from "./components/ProtectedRoute";
import HomeRedirect from "./components/HomeRedirect";
import Login from "./pages/Login";
import ForgotPassword from "./pages/ForgotPassword";
import ResetPassword from "./pages/ResetPassword";
import Dashboard from "./pages/Dashboard";
import DashboardOverview from "./pages/DashboardOverview";
import Events from "./pages/Events";
import Impressum from "./pages/Impressum";
import Datenschutz from "./pages/Datenschutz";
import NotFound from "./pages/NotFound";
import ErrorBoundary from "./components/ErrorBoundary";
import 'react-toastify/dist/ReactToastify.css';
import './styles/toast.css';
import { ToastContainer } from "react-toastify";
import Footer from "./components/Footer";

// Create a client for TanStack Query
const queryClient = new QueryClient({
    defaultOptions: {
        queries: {
            retry: 1,
            refetchOnWindowFocus: false,
        },
    },
});

const App = () => {
    return (
        <QueryClientProvider client={queryClient}>
            <AuthProvider>
                <div className="min-h-screen bg-[var(--canvas)] flex flex-col">
                    <ToastContainer
                        position="top-right"
                        autoClose={5000}
                        hideProgressBar={false}
                        newestOnTop={false}
                        closeOnClick
                        rtl={false}
                        pauseOnFocusLoss
                        draggable
                        pauseOnHover
                        theme="light"
                    />
                    <BrowserRouter>
                        <ErrorBoundary>
                            <div className="flex-1">
                                <Routes>
                                    <Route path="/"
                                        element={<HomeRedirect />} />
                                    <Route path="/login" element={<Login />} />
                                    <Route path="/forgot-password"
                                        element={<ForgotPassword />} />
                                    <Route path="/reset-password"
                                        element={<ResetPassword />} />
                                    <Route path="/dashboard"
                                        element={
                                            <ProtectedRoute>
                                                 <DashboardOverview />
                                            </ProtectedRoute>
                                        } />
                                    <Route path="/dashboard/arbeitsstunden"
                                        element={
                                            <ProtectedRoute>
                                                <Dashboard />
                                            </ProtectedRoute>
                                        } />
                                    <Route path="/dashboard/veranstaltungen"
                                        element={
                                            <ProtectedRoute>
                                                <Events />
                                            </ProtectedRoute>
                                        } />
                                    <Route path="/impressum" element={<Impressum />} />
                                    <Route path="/datenschutz" element={<Datenschutz />} />
                                    <Route path="*" element={<NotFound />} />
                                </Routes>
                            </div>
                            <Footer />
                        </ErrorBoundary>
                    </BrowserRouter>
                </div>
            </AuthProvider>
        </QueryClientProvider>
    );
};

export default App;
